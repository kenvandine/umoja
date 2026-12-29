//! GNOME's saved monitor layouts, `~/.config/monitors.xml`.
//!
//! Both sessions keep their layouts across the other: a layout chosen in
//! Umoja is added to the file in a form mutter picks up, and one chosen in
//! GNOME is imported at the next Umoja login (`import`).
//!
//! What mutter (meta-monitor-config-store.c) asks of the file:
//! * It finds a layout by the exact set of connected monitors, each with
//!   connector, vendor, product and serial number, the switched-off ones
//!   included. The connector is the kernel's ("DP-10"), not Mir's name for it.
//! * So a dock whose monitors come back on other connectors needs the layout
//!   once for each set of connectors (`port_sets`, `learn_ports`).
//! * One layout it finds invalid makes it reject the whole file, so nothing
//!   that breaks its rules may be written (`acceptable`).

use crate::outputs::{self, MonitorConfig};
use std::fmt::Write as _;
use std::ops::Range;

/// A monitor as mutter names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Spec {
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub serial: String,
}

const UNKNOWN: &str = "unknown";

impl Spec {
    /// Whether the monitor can be told from another of the same make.
    pub fn has_serial(&self) -> bool {
        self.vendor != UNKNOWN && self.serial != UNKNOWN && self.serial != "0x00000000"
    }

    /// The same monitor, maybe on another connector.
    fn same_monitor(&self, other: &Spec) -> bool {
        (&self.vendor, &self.product, &self.serial) == (&other.vendor, &other.product, &other.serial)
            && (self.has_serial() || self.connector == other.connector)
    }
}

/// A connected monitor: Mir's name for its connector, and mutter's spec.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Port {
    pub mir: String,
    pub spec: Spec,
}

#[derive(Debug, Clone)]
struct SavedMonitor {
    spec: Spec,
    /// Where the connector's name is in the file.
    connector_at: Range<usize>,
    /// `connector` is as in the file.
    config: MonitorConfig,
    /// Settings Umoja doesn't have (HDR, colour depth...), as in the file.
    extras: String,
}

/// One `<configuration>`.
#[derive(Debug, Clone)]
struct Saved {
    range: Range<usize>,
    /// Positions are in physical pixels (`<layoutmode>physical`).
    physical: bool,
    monitors: Vec<SavedMonitor>,
}

fn child<'a, 'i>(node: roxmltree::Node<'a, 'i>, path: &[&str]) -> Option<roxmltree::Node<'a, 'i>> {
    path.iter().try_fold(node, |n, name| n.children().find(|c| c.has_tag_name(*name)))
}

fn text<'a>(node: roxmltree::Node<'a, '_>, path: &[&str]) -> Option<&'a str> {
    child(node, path)?.text().map(str::trim)
}

fn number<T: std::str::FromStr>(node: roxmltree::Node, path: &[&str], default: T) -> T {
    text(node, path).and_then(|s| s.parse().ok()).unwrap_or(default)
}

fn parse_spec(node: roxmltree::Node) -> Option<(Spec, Range<usize>)> {
    let field = |name: &str| text(node, &[name]).unwrap_or(UNKNOWN).to_string();
    let connector = child(node, &["connector"])?.first_child()?;
    let spec = Spec {
        connector: connector.text()?.trim().to_string(),
        vendor: field("vendor"),
        product: field("product"),
        serial: field("serial"),
    };
    Some((spec, connector.range()))
}

fn rotation_from_gnome(rotation: &str) -> &'static str {
    match rotation {
        "left" => "left",
        "right" => "right",
        "upside_down" => "inverted",
        _ => "normal",
    }
}

fn parse(xml: &str) -> Option<Vec<Saved>> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    if !root.has_tag_name("monitors") {
        return None;
    }
    let mut all = Vec::new();
    for conf in root.children().filter(|c| c.has_tag_name("configuration")) {
        let mut monitors = Vec::new();
        for lm in conf.children().filter(|c| c.has_tag_name("logicalmonitor")) {
            for mon in lm.children().filter(|c| c.has_tag_name("monitor")) {
                let Some((spec, connector_at)) = child(mon, &["monitorspec"]).and_then(parse_spec) else {
                    continue;
                };
                let config = MonitorConfig {
                    connector: spec.connector.clone(),
                    x: number(lm, &["x"], 0),
                    y: number(lm, &["y"], 0),
                    scale: number(lm, &["scale"], 1.0),
                    width: number(mon, &["mode", "width"], 0),
                    height: number(mon, &["mode", "height"], 0),
                    rate: number(mon, &["mode", "rate"], 60.0),
                    rotation: rotation_from_gnome(text(lm, &["transform", "rotation"]).unwrap_or("")),
                    primary: text(lm, &["primary"]) == Some("yes"),
                    enabled: true,
                };
                let extras = mon
                    .children()
                    .filter(|c| c.is_element() && !c.has_tag_name("monitorspec") && !c.has_tag_name("mode"))
                    .map(|c| format!("        {}\n", &xml[c.range()]))
                    .collect();
                monitors.push(SavedMonitor { spec, connector_at, config, extras });
            }
        }
        for off in conf.children().filter(|c| c.has_tag_name("disabled")) {
            for node in off.children().filter(|c| c.has_tag_name("monitorspec")) {
                if let Some((spec, connector_at)) = parse_spec(node) {
                    let config = MonitorConfig { connector: spec.connector.clone(), ..Default::default() };
                    monitors.push(SavedMonitor { spec, connector_at, config, extras: String::new() });
                }
            }
        }
        if !monitors.is_empty() {
            let physical = text(conf, &["layoutmode"]) == Some("physical");
            all.push(Saved { range: conf.range(), physical, monitors });
        }
    }
    Some(all)
}

/// The connected monitor a saved one is, on whichever connector.
fn port_of<'a>(spec: &Spec, ports: &'a [Port]) -> Option<&'a Port> {
    ports.iter().find(|p| p.spec == *spec).or_else(|| {
        ports.iter().find(|p| p.spec.same_monitor(spec))
    }).or_else(|| {
        // Umoja used to write its own connector names and no monitor.
        let old = (&*spec.vendor, &*spec.product, &*spec.serial) == (UNKNOWN, UNKNOWN, UNKNOWN);
        ports.iter().find(|p| old && p.mir == outputs::mir_connector(&spec.connector))
    })
}

impl Saved {
    /// The layout with Mir's connector names, if all its monitors are
    /// connected.
    fn for_mir(&self, ports: &[Port]) -> Option<Vec<MonitorConfig>> {
        let mut out: Vec<MonitorConfig> = Vec::new();
        for m in &self.monitors {
            let connector = port_of(&m.spec, ports)?.mir.clone();
            if out.iter().any(|c| c.connector == connector) {
                return None;
            }
            out.push(MonitorConfig { connector, ..m.config.clone() });
        }
        Some(out)
    }

    /// Mutter would find it for these connectors.
    fn is_exact(&self, ports: &[Port]) -> bool {
        self.monitors.iter().all(|m| ports.iter().any(|p| p.spec == m.spec))
    }

    /// Written by an Umoja that didn't name the monitors. Of no use to GNOME.
    fn is_old_umoja(&self, ports: &[Port]) -> bool {
        self.monitors.iter().any(|m| {
            m.spec.vendor == UNKNOWN
                && (m.spec.connector.starts_with("DisplayPort-")
                    || port_of(&m.spec, ports).is_some_and(|p| p.spec.vendor != UNKNOWN))
        })
    }

    fn same_monitors(&self, specs: &[Spec]) -> bool {
        self.monitors.len() == specs.len()
            && specs.iter().all(|s| self.monitors.iter().any(|m| m.spec.same_monitor(s)))
    }
}

/// The saved layouts whose monitors are all connected, the best match first.
fn usable(saved: &[Saved], ports: &[Port]) -> Vec<Vec<MonitorConfig>> {
    let mut found: Vec<(&Saved, Vec<MonitorConfig>)> =
        saved.iter().filter_map(|s| Some((s, s.for_mir(ports)?))).collect();
    found.sort_by_key(|(s, _)| (s.is_old_umoja(ports), !s.is_exact(ports), s.physical));
    found.into_iter().map(|(_, l)| l).collect()
}

fn sorted<'a>(names: impl Iterator<Item = &'a String>) -> Vec<&'a str> {
    let mut v: Vec<&str> = names.map(String::as_str).collect();
    v.sort_unstable();
    v
}

/// The primary monitor stored for this set of switched-on outputs (Mir's
/// names), as mutter picks it on hotplug.
fn primary_for(saved: &[Saved], ports: &[Port], on: &[String]) -> Option<String> {
    let want = sorted(on.iter());
    usable(saved, ports)
        .into_iter()
        .filter(|l| sorted(l.iter().filter(|c| c.enabled).map(|c| &c.connector)) == want)
        .find_map(|l| l.into_iter().find(|c| c.enabled && c.primary).map(|c| c.connector))
}

/// The layout to start with: the one for all the connected monitors. With the
/// lid closed, GNOME leaves the panel out of what it saves; take that one,
/// and the panel from the other, or from `own`, Umoja's layout until now.
fn layout_for(
    saved: &[Saved],
    ports: &[Port],
    lid_closed: bool,
    own: Option<Vec<MonitorConfig>>,
) -> Option<Vec<MonitorConfig>> {
    let usable = usable(saved, ports);
    let find = |want: Vec<&str>| {
        usable.iter().find(|l| sorted(l.iter().map(|c| &c.connector)) == want).cloned()
    };
    let all = find(sorted(ports.iter().map(|p| &p.mir)));
    let is_panel = |name: &str| crate::display_config::is_builtin(name);
    let others = sorted(ports.iter().map(|p| &p.mir).filter(|n| !is_panel(n)));
    if !lid_closed || others.is_empty() || others.len() == ports.len() {
        return all;
    }
    let Some(mut layout) = find(others) else {
        return all;
    };
    let Some(all) = all.or(own) else {
        return Some(layout);
    };
    let (panels, rest): (Vec<_>, Vec<_>) =
        all.into_iter().partition(|c| is_panel(&c.connector));
    let connected = |c: &MonitorConfig| ports.iter().any(|p| p.mir == c.connector);
    let panels: Vec<_> = panels.into_iter().filter(connected).collect();
    let (on, off): (Vec<_>, Vec<_>) = panels.into_iter().partition(|c| c.enabled);
    let left_of_rest = |p: &MonitorConfig| rest.iter().filter(|c| c.enabled).all(|c| p.x < c.x);
    if on.len() == 1 && left_of_rest(&on[0]) {
        let (width, _) = on[0].logical_size();
        layout.iter_mut().for_each(|c| c.x += width);
        layout.push(MonitorConfig { x: 0, y: 0, primary: false, ..on[0].clone() });
    } else {
        layout = crate::display_config::with_panel_on(layout, &on);
    }
    layout.extend(off);
    Some(layout)
}

/// Monitors in one place showing the same picture.
type Group<'a> = Vec<&'a (Spec, MonitorConfig)>;

fn groups(layout: &[(Spec, MonitorConfig)]) -> Vec<Group<'_>> {
    let mut groups: Vec<Group> = Vec::new();
    for m in layout.iter().filter(|(_, c)| c.enabled) {
        let place = |c: &MonitorConfig| (c.x, c.y, c.width, c.height, c.rotation);
        match groups.iter_mut().find(|g| {
            place(&g[0].1) == place(&m.1) && g[0].1.scale == m.1.scale
        }) {
            Some(g) => g.push(m),
            None => groups.push(vec![m]),
        }
    }
    groups
}

/// Mutter's rules for a layout (meta_verify_monitors_config).
fn acceptable(groups: &[Group]) -> bool {
    let whole = |px: u32, scale: f64| {
        let size = px as f32 / scale as f32;
        size > 0.0 && size.floor() == size
    };
    let fits = groups.iter().map(|g| &g[0].1).all(|c| {
        c.scale > 0.0 && c.rate > 0.0 && whole(c.width, c.scale) && whole(c.height, c.scale)
    });
    let rects: Vec<(i32, i32, i32, i32)> = groups
        .iter()
        .map(|g| {
            let (w, h) = g[0].1.logical_size();
            (g[0].1.x, g[0].1.y, g[0].1.x + w, g[0].1.y + h)
        })
        .collect();
    let overlap = |a0: i32, a1: i32, b0: i32, b1: i32| a0 < b1 && b0 < a1;
    let apart = rects.iter().enumerate().all(|(i, a)| {
        rects[..i].iter().all(|b| !(overlap(a.0, a.2, b.0, b.2) && overlap(a.1, a.3, b.1, b.3)))
    });
    let touch = |a: &(i32, i32, i32, i32), b: &(i32, i32, i32, i32)| {
        ((a.0 == b.2 || a.2 == b.0) && overlap(a.1, a.3, b.1, b.3))
            || ((a.1 == b.3 || a.3 == b.1) && overlap(a.0, a.2, b.0, b.2))
    };
    let mut reached = vec![false; rects.len()];
    let mut next: Vec<usize> = (0..rects.len().min(1)).collect();
    while let Some(i) = next.pop() {
        if !std::mem::replace(&mut reached[i], true) {
            next.extend((0..rects.len()).filter(|j| touch(&rects[i], &rects[*j])));
        }
    }
    fits && apart
        && !rects.is_empty()
        && reached.iter().all(|r| *r)
        && rects.iter().map(|r| r.0).min() == Some(0)
        && rects.iter().map(|r| r.1).min() == Some(0)
        && groups.iter().filter(|g| g.iter().any(|(_, c)| c.primary)).count() == 1
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn write_spec(x: &mut String, spec: &Spec, indent: &str) {
    let _ = write!(
        x,
        "{indent}<monitorspec>\n{indent}  <connector>{}</connector>\n{indent}  <vendor>{}</vendor>\n{indent}  <product>{}</product>\n{indent}  <serial>{}</serial>\n{indent}</monitorspec>\n",
        escape(&spec.connector),
        escape(&spec.vendor),
        escape(&spec.product),
        escape(&spec.serial),
    );
}

/// One `<configuration>`; `extras` gives what a monitor keeps from before.
fn render(layout: &[(Spec, MonitorConfig)], extras: &dyn Fn(&Spec) -> String) -> String {
    let mut x = String::from("  <configuration>\n    <layoutmode>logical</layoutmode>\n");
    for group in groups(layout) {
        let c = &group[0].1;
        let _ = write!(
            x,
            "    <logicalmonitor>\n      <x>{}</x>\n      <y>{}</y>\n      <scale>{}</scale>\n",
            c.x, c.y, c.scale
        );
        if group.iter().any(|(_, c)| c.primary) {
            x.push_str("      <primary>yes</primary>\n");
        }
        let rotation = match c.rotation {
            "inverted" => "upside_down",
            r => r,
        };
        if matches!(rotation, "left" | "right" | "upside_down") {
            let _ = write!(
                x,
                "      <transform>\n        <rotation>{rotation}</rotation>\n        <flipped>no</flipped>\n      </transform>\n"
            );
        }
        for (spec, c) in group {
            x.push_str("      <monitor>\n");
            write_spec(&mut x, spec, "        ");
            let _ = write!(
                x,
                "        <mode>\n          <width>{}</width>\n          <height>{}</height>\n          <rate>{:.3}</rate>\n        </mode>\n{}      </monitor>\n",
                c.width, c.height, c.rate, extras(spec)
            );
        }
        x.push_str("    </logicalmonitor>\n");
    }
    if layout.iter().any(|(_, c)| !c.enabled) {
        x.push_str("    <disabled>\n");
        for (spec, _) in layout.iter().filter(|(_, c)| !c.enabled) {
            write_spec(&mut x, spec, "      ");
        }
        x.push_str("    </disabled>\n");
    }
    x.push_str("  </configuration>\n");
    x
}

/// The connectors these monitors are known to turn up on: where they are now,
/// and where a saved layout has all but the built-in ones.
fn port_sets(now: &[Spec], saved: &[Saved]) -> Vec<Vec<Spec>> {
    let mut sets = vec![now.to_vec()];
    for s in saved {
        let place = |spec: &Spec| {
            s.monitors.iter().find(|m| spec.has_serial() && m.spec.same_monitor(spec)).map(|m| m.spec.clone())
        };
        let set: Option<Vec<Spec>> = now
            .iter()
            .map(|n| {
                place(n).or_else(|| crate::display_config::is_builtin(&n.connector).then(|| n.clone()))
            })
            .collect();
        if let Some(set) = set {
            let clash = set.iter().enumerate().any(|(i, a)| set[..i].iter().any(|b| b.connector == a.connector));
            if !clash && !sets.contains(&set) {
                sets.push(set);
            }
        }
    }
    sets
}

const EMPTY: &str = "<monitors version=\"2\">\n</monitors>\n";
const END: &str = "</monitors>";

/// The file without the layouts in `drop`, and with `add` after the rest.
/// What stays is left exactly as it was.
fn edit(xml: &str, drop: &[&Saved], add: &str) -> Option<String> {
    let end = xml.rfind(END)?;
    let mut out = String::with_capacity(xml.len() + add.len());
    let mut at = 0;
    for s in drop {
        out.push_str(xml[at..s.range.start].trim_end_matches([' ', '\t']));
        at = s.range.end;
        at += xml[at..].starts_with('\n') as usize;
    }
    out.push_str(&xml[at..end]);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(add);
    out.push_str(&xml[end..]);
    Some(out)
}

/// `xml` with a layout chosen in Umoja, in place of what it had for the same
/// monitors. None if mutter wouldn't accept it. `rate` gives the exact rate
/// of the mode nearest to a config's: mutter wants it to 0.001 Hz.
fn with_layout(
    xml: &str,
    layout: &[MonitorConfig],
    ports: &[Port],
    rate: &dyn Fn(&MonitorConfig) -> f64,
) -> Option<String> {
    let (xml, saved) = match parse(xml) {
        Some(saved) if xml.contains(END) => (xml, saved),
        _ => (EMPTY, Vec::new()), // nothing there that GNOME could read
    };
    let on = || layout.iter().filter(|c| c.enabled);
    let (left, top) = (on().map(|c| c.x).min()?, on().map(|c| c.y).min()?);
    let mut named = Vec::new();
    for c in layout {
        let port = match ports.iter().find(|p| p.mir == c.connector) {
            Some(port) => port,
            None if !c.enabled => continue, // off, and gone since
            None => return None,
        };
        let mut c = c.clone();
        if c.enabled {
            c.x -= left;
            c.y -= top;
            c.rate = rate(&c);
        }
        named.push((port.spec.clone(), c));
    }
    if !named.iter().any(|(_, c)| c.enabled && c.primary) {
        named.iter_mut().filter(|(_, c)| c.enabled).min_by_key(|(_, c)| (c.x, c.y))?.1.primary = true;
    }
    if !acceptable(&groups(&named)) {
        return None;
    }
    let specs: Vec<Spec> = named.iter().map(|(s, _)| s.clone()).collect();
    let replaced: Vec<&Saved> = saved
        .iter()
        .filter(|s| s.is_old_umoja(ports) || (!s.physical && s.same_monitors(&specs)))
        .collect();
    let extras = |spec: &Spec| {
        let mut before = replaced.iter().flat_map(|s| &s.monitors).filter(|m| m.config.enabled);
        before.find(|m| m.spec.same_monitor(spec)).map(|m| m.extras.clone()).unwrap_or_default()
    };
    let add: String = port_sets(&specs, &saved)
        .into_iter()
        .map(|set| {
            let layout: Vec<_> = set.into_iter().zip(named.iter().map(|(_, c)| c.clone())).collect();
            render(&layout, &extras)
        })
        .collect();
    edit(xml, &replaced, &add)
}

/// `xml` with a copy of each saved layout for the connectors its monitors are
/// on now, if there is none yet. None if nothing is missing.
fn learn_ports(xml: &str, ports: &[Port]) -> Option<String> {
    let saved = parse(xml)?;
    let mut have: Vec<(bool, Vec<Spec>)> = Vec::new();
    let key = |physical: bool, mut specs: Vec<Spec>| {
        specs.sort_by(|a, b| a.connector.cmp(&b.connector));
        (physical, specs)
    };
    for s in &saved {
        have.push(key(s.physical, s.monitors.iter().map(|m| m.spec.clone()).collect()));
    }
    let mut add = String::new();
    for s in saved.iter().filter(|s| !s.is_old_umoja(ports)) {
        let now: Option<Vec<Spec>> = s
            .monitors
            .iter()
            .map(|m| ports.iter().find(|p| p.spec.same_monitor(&m.spec)).map(|p| p.spec.clone()))
            .collect();
        let Some(now) = now else { continue };
        let new = key(s.physical, now.clone());
        if have.contains(&new) {
            continue;
        }
        have.push(new);
        let mut names: Vec<(&Range<usize>, &str)> =
            s.monitors.iter().map(|m| &m.connector_at).zip(now.iter().map(|n| &*n.connector)).collect();
        names.sort_by_key(|(at, _)| at.start);
        add.push_str("  ");
        let mut at = s.range.start;
        for (range, name) in names {
            add.push_str(&xml[at..range.start]);
            add.push_str(&escape(name));
            at = range.end;
        }
        add.push_str(&xml[at..s.range.end]);
        add.push('\n');
    }
    if add.is_empty() { None } else { edit(xml, &[], &add) }
}

fn file() -> std::path::PathBuf {
    outputs::config_dir().join("monitors.xml")
}

/// The primary monitor GNOME or Umoja stored for these outputs (Mir's names).
pub(crate) fn stored_primary(on: &[String]) -> Option<String> {
    let saved = parse(&std::fs::read_to_string(file()).ok()?)?;
    primary_for(&saved, &crate::display_config::ports_of(on), on)
}

/// Store layouts chosen in Umoja, so that they also apply in GNOME.
pub(crate) fn save(layouts: &[Vec<MonitorConfig>]) -> std::io::Result<()> {
    let before = match std::fs::read_to_string(file()) {
        Ok(xml) => xml,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let ports = crate::display_config::ports();
    let mut xml = before.clone();
    for layout in layouts {
        match with_layout(&xml, layout, &ports, &crate::display_config::exact_rate) {
            Some(new) => xml = new,
            None => tracing::warn!("this monitor layout can't be stored for GNOME"),
        }
    }
    if xml == before {
        return Ok(());
    }
    if !before.is_empty() {
        // Once, so that what GNOME had saved can be got back.
        let backup = file().with_extension("xml.umoja-backup");
        if !backup.exists() {
            let _ = std::fs::write(backup, &before);
        }
    }
    write_atomic(&file(), &xml, None)
}

/// Write the file whole or not at all: mutter rejects a truncated one, and
/// would lose every layout in it. `time` is the modification time to give it.
fn write_atomic(path: &std::path::Path, content: &str, time: Option<std::time::SystemTime>) -> std::io::Result<()> {
    let tmp = path.with_extension("xml.umoja-tmp");
    let write = || -> std::io::Result<()> {
        let f = std::fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut &f, content.as_bytes())?;
        if let Some(time) = time {
            f.set_modified(time)?;
        }
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The monitors are on other connectors than before: let GNOME find their
/// layouts there too.
pub(crate) fn monitors_moved() {
    let path = file();
    let Ok(xml) = std::fs::read_to_string(&path) else { return };
    let Some(new) = learn_ports(&xml, &crate::display_config::ports()) else { return };
    // No new choice of the user's to import at the next login: keep the time.
    let time = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    if let Err(e) = write_atomic(&path, &new, time) {
        return tracing::warn!(error = %e, "could not update monitors.xml");
    }
    tracing::info!("stored GNOME's monitor layouts for the new connectors too");
}

/// Whether GNOME's file changed after Umoja's own.
pub(crate) fn changed_since(display_file: &str) -> bool {
    let time = |p: std::path::PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    match (time(file()), time(outputs::config_dir().join(display_file))) {
        (Some(gnome), Some(mir)) => gnome > mir,
        (gnome, _) => gnome.is_some(),
    }
}

/// Take over the layout GNOME has for the connected monitors. False if it has
/// none; Umoja's own then stays.
pub(crate) fn import(display_file: &str, lid_closed: bool) -> bool {
    let Ok(xml) = std::fs::read_to_string(file()) else {
        return false;
    };
    let Some(saved) = parse(&xml) else {
        tracing::warn!("could not parse monitors.xml");
        return false;
    };
    let path = outputs::config_dir().join(display_file);
    let own = std::fs::read_to_string(&path).ok().and_then(|y| outputs::parse_display_yaml(&y));
    let Some(layout) = layout_for(&saved, &crate::display_config::ports(), lid_closed, own) else {
        tracing::info!("no GNOME monitor layout for these monitors");
        return false;
    };
    if let Err(e) = std::fs::write(&path, outputs::render_display_yaml(&[layout])) {
        tracing::warn!(error = %e, "could not write display config");
        return false;
    }
    tracing::info!(path = %path.display(), "imported GNOME monitor layout");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(connector: &str, vendor: &str, product: &str, serial: &str) -> Spec {
        Spec {
            connector: connector.into(),
            vendor: vendor.into(),
            product: product.into(),
            serial: serial.into(),
        }
    }

    /// A laptop on a dock, whose monitors A and B are on these connectors.
    /// Mir's numbers differ from the kernel's.
    fn docked(a: u32, b: u32) -> Vec<Port> {
        let port = |mir: String, spec| Port { mir, spec };
        vec![
            port("eDP-1".into(), spec("eDP-1", "LAP", "0x1234", "0x00000001")),
            port(format!("DisplayPort-{}", a - 2), spec(&format!("DP-{a}"), "ACR", "Mon & Co", "A")),
            port(format!("DisplayPort-{}", b - 2), spec(&format!("DP-{b}"), "ACR", "Mon & Co", "B")),
        ]
    }

    fn at(connector: &str, x: i32, width: u32, primary: bool) -> MonitorConfig {
        MonitorConfig {
            connector: connector.into(),
            x,
            y: 0,
            scale: 1.0,
            width,
            height: 1440,
            rate: 143.99,
            rotation: "normal",
            primary,
            enabled: true,
        }
    }

    fn exact(_: &MonitorConfig) -> f64 {
        143.9912
    }

    /// Mutter's lookup: the layout for exactly these specs, as (connector, x).
    fn mutter_finds(xml: &str, specs: &[&Spec]) -> Option<Vec<(String, i32)>> {
        let saved = parse(xml).unwrap();
        let hits: Vec<&Saved> = saved
            .iter()
            .filter(|s| {
                !s.physical
                    && s.monitors.len() == specs.len()
                    && specs.iter().all(|w| s.monitors.iter().any(|m| m.spec == **w))
            })
            .collect();
        assert!(hits.len() < 2, "two layouts for the same monitors");
        let mut l: Vec<_> =
            hits.first()?.monitors.iter().map(|m| (m.spec.connector.clone(), m.config.x)).collect();
        l.sort();
        Some(l)
    }

    fn pair(a: &str, ax: i32, b: &str, bx: i32) -> Option<Vec<(String, i32)>> {
        let mut l = vec![(a.to_string(), ax), (b.to_string(), bx)];
        l.sort();
        Some(l)
    }

    /// GNOME's own: B left of A, for the dock's monitors with the lid closed.
    fn gnome(a: u32, b: u32) -> String {
        let p = docked(a, b);
        let layout =
            [(p[1].spec.clone(), at("", 2560, 2560, true)), (p[2].spec.clone(), at("", 0, 2560, false))];
        let extras = |s: &Spec| match &*s.serial {
            "A" => "        <colormode>bt2100</colormode>\n".to_string(),
            _ => String::new(),
        };
        edit(EMPTY, &[], &render(&layout, &extras)).unwrap()
    }

    #[test]
    fn gnome_keeps_its_other_layouts() {
        let other = "  <configuration>\n    <layoutmode>logical</layoutmode>\n    <logicalmonitor>\n      <x>0</x><y>0</y><scale>1</scale><primary>yes</primary>\n      <monitor><monitorspec><connector>HDMI-1</connector><vendor>DEL</vendor><product>TV</product><serial>7</serial></monitorspec><mode><width>1920</width><height>1080</height><rate>60.000</rate></mode></monitor>\n    </logicalmonitor>\n  </configuration>\n";
        let before = format!("<monitors version=\"2\">\n{other}</monitors>\n");
        let ports = docked(10, 11);
        let layout = [at("DisplayPort-8", 0, 2560, true), at("DisplayPort-9", 2560, 2560, false)];
        let after = with_layout(&before, &layout, &ports, &exact).unwrap();
        assert!(after.contains(other));
        assert_eq!(
            mutter_finds(&after, &[&ports[1].spec, &ports[2].spec]),
            pair("DP-10", 0, "DP-11", 2560)
        );
        assert!(after.contains("<rate>143.991</rate>"));
        assert!(after.contains("<product>Mon &amp; Co</product>"));
        // Chosen again: replaced, not added.
        assert_eq!(with_layout(&after, &layout, &ports, &exact).unwrap(), after);
    }

    #[test]
    fn a_layout_is_stored_for_every_known_connector() {
        let both = edit(&gnome(8, 9), &[], &{
            let g = gnome(10, 11);
            let s = parse(&g).unwrap();
            format!("  {}\n", &g[s[0].range.clone()])
        })
        .unwrap();
        // Lid open, the panel in the middle, now on DP-10 and DP-11.
        let now = docked(10, 11);
        let open = [
            at("DisplayPort-8", 5440, 2560, false),
            at("DisplayPort-9", 0, 2560, false),
            at("eDP-1", 2560, 2880, true),
        ];
        let xml = with_layout(&both, &open, &now, &exact).unwrap();
        for ports in [docked(10, 11), docked(8, 9)] {
            let all: Vec<&Spec> = ports.iter().map(|p| &p.spec).collect();
            let found = mutter_finds(&xml, &all).unwrap();
            assert!(found.contains(&(ports[1].spec.connector.clone(), 5440)));
            assert!(found.contains(&(ports[2].spec.connector.clone(), 0)));
            // Those with the lid closed are still there.
            assert!(mutter_finds(&xml, &all[1..]).is_some());
        }
        // The monitors swapped with the lid closed: on both sets, and what
        // Umoja has no setting for is kept.
        let closed = [at("DisplayPort-8", 0, 2560, true), at("DisplayPort-9", 2560, 2560, false)];
        let xml = with_layout(&xml, &closed, &now, &exact).unwrap();
        for (a, b) in [(8, 9), (10, 11)] {
            let p = docked(a, b);
            assert_eq!(
                mutter_finds(&xml, &[&p[1].spec, &p[2].spec]),
                pair(&format!("DP-{a}"), 0, &format!("DP-{b}"), 2560)
            );
        }
        assert_eq!(xml.matches("bt2100").count(), 2);
        assert_eq!(parse(&xml).unwrap().len(), 4);
    }

    #[test]
    fn layouts_follow_monitors_to_new_connectors() {
        let xml = gnome(8, 9);
        assert_eq!(learn_ports(&xml, &docked(8, 9)), None);
        let new = learn_ports(&xml, &docked(10, 11)).unwrap();
        for (a, b) in [(8, 9), (10, 11)] {
            let p = docked(a, b);
            assert_eq!(
                mutter_finds(&new, &[&p[1].spec, &p[2].spec]),
                pair(&format!("DP-{a}"), 2560, &format!("DP-{b}"), 0)
            );
        }
        assert_eq!(new.matches("bt2100").count(), 2);
        assert_eq!(learn_ports(&new, &docked(10, 11)), None);
        // One of them isn't there.
        assert_eq!(learn_ports(&xml, &docked(10, 11)[..2]), None);
    }

    #[test]
    fn nothing_that_mutter_rejects() {
        let ports = docked(10, 11);
        let try_layout = |l: &[MonitorConfig]| with_layout("", l, &ports, &exact);
        let (a, b) = ("DisplayPort-8", "DisplayPort-9");
        // A gap, an overlap, touching corners, half a pixel.
        assert!(try_layout(&[at(a, 0, 2560, true), at(b, 2561, 2560, false)]).is_none());
        assert!(try_layout(&[at(a, 0, 2560, true), at(b, 2000, 2560, false)]).is_none());
        let corner = MonitorConfig { y: 1440, ..at(b, 2560, 2560, false) };
        assert!(try_layout(&[at(a, 0, 2560, true), corner]).is_none());
        assert!(try_layout(&[MonitorConfig { scale: 1.5, ..at(a, 0, 2560, true) }]).is_none());
        // Offset, and no primary: put right.
        let xml = try_layout(&[at(b, 2880, 2560, false), at(a, 5440, 2560, false)]).unwrap();
        assert_eq!(mutter_finds(&xml, &[&ports[1].spec, &ports[2].spec]), pair("DP-10", 2560, "DP-11", 0));
        assert_eq!(xml.matches("<primary>").count(), 1);
        // Mirrored: one logical monitor, not two on top of each other.
        let xml = try_layout(&[at(a, 0, 1920, true), at(b, 0, 1920, false)]).unwrap();
        assert_eq!(xml.matches("<logicalmonitor>").count(), 1);
        assert_eq!(xml.matches("<monitor>").count(), 2);
        // Switched off: mutter looks for it too.
        let off = MonitorConfig { connector: "eDP-1".into(), ..Default::default() };
        let xml = try_layout(&[at(a, 0, 2560, true), at(b, 2560, 2560, false), off]).unwrap();
        let all: Vec<&Spec> = ports.iter().map(|p| &p.spec).collect();
        assert!(mutter_finds(&xml, &all).is_some());
        assert!(xml.contains("<disabled>\n      <monitorspec>\n        <connector>eDP-1<"));
        // Off and not connected: not part of it.
        let gone = MonitorConfig { connector: "DisplayPort-3".into(), ..Default::default() };
        let xml = try_layout(&[at(a, 0, 2560, true), gone.clone()]).unwrap();
        assert!(!xml.contains("<disabled>"));
        assert!(try_layout(&[MonitorConfig { enabled: true, ..gone }]).is_none());
    }

    /// As Umoja wrote it before, after GNOME had read and rewritten it.
    const OLD: &str = "  <configuration>\n    <layoutmode>physical</layoutmode>\n    <logicalmonitor><x>2880</x><y>0</y><scale>1</scale><primary>yes</primary><monitor><monitorspec><connector>DisplayPort-9</connector><vendor>unknown</vendor><product>unknown</product><serial>unknown</serial></monitorspec><mode><width>2560</width><height>1440</height><rate>143.990</rate></mode></monitor></logicalmonitor>\n    <logicalmonitor><x>0</x><y>0</y><scale>1</scale><monitor><monitorspec><connector>eDP-1</connector><vendor>unknown</vendor><product>unknown</product><serial>unknown</serial></monitorspec><mode><width>2880</width><height>1800</height><rate>120.000</rate></mode></monitor></logicalmonitor>\n    <logicalmonitor><x>5440</x><y>0</y><scale>1</scale><monitor><monitorspec><connector>DisplayPort-8</connector><vendor>unknown</vendor><product>unknown</product><serial>unknown</serial></monitorspec><mode><width>2560</width><height>1440</height><rate>144.000</rate></mode></monitor></logicalmonitor>\n  </configuration>\n";

    #[test]
    fn imports_the_layout_for_these_monitors() {
        let xml = edit(&gnome(8, 9), &[], OLD).unwrap();
        let saved = parse(&xml).unwrap();
        let ports = docked(10, 11);
        let place = |l: Vec<MonitorConfig>| -> Vec<(String, i32)> {
            let mut l: Vec<_> = l.into_iter().map(|c| (c.connector, c.x)).collect();
            l.sort();
            l
        };
        let want = |a: i32, b: i32, p: i32| {
            vec![("DisplayPort-8".to_string(), a), ("DisplayPort-9".to_string(), b), ("eDP-1".to_string(), p)]
        };
        // Lid open: the one with the panel, though Umoja's own old one.
        assert_eq!(place(layout_for(&saved, &ports, false, None).unwrap()), want(5440, 2880, 0));
        // Lid closed: GNOME's, though saved on other connectors, and the
        // panel back where it was.
        let closed = layout_for(&saved, &ports, true, None).unwrap();
        assert_eq!(closed.iter().find(|c| c.primary).unwrap().connector, "DisplayPort-8");
        assert_eq!(place(closed), want(5440, 2880, 0));
        // GNOME never saw the panel: from Umoja's own file, right or left.
        let gnome_only = parse(&gnome(8, 9)).unwrap();
        for (x, expect) in [(0, want(5440, 2880, 0)), (5120, want(2560, 0, 5120))] {
            let rest = if x == 0 { 2880 } else { 0 };
            let own = [
                MonitorConfig { height: 1800, ..at("eDP-1", x, 2880, false) },
                at("DisplayPort-3", rest, 2560, true),
                at("DisplayPort-4", rest + 2560, 2560, false),
            ];
            let own = outputs::parse_display_yaml(&outputs::render_display_yaml(&[own.to_vec()]));
            assert_eq!(place(layout_for(&gnome_only, &ports, true, own).unwrap()), expect);
        }
        // Without the dock there is none.
        assert!(layout_for(&saved, &ports[..1], false, None).is_none());
        // The primary, by the outputs that are on.
        let on = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let primary = |names: &[&str]| primary_for(&saved, &ports, &on(names));
        assert_eq!(primary(&["DisplayPort-9", "DisplayPort-8"]).as_deref(), Some("DisplayPort-8"));
        assert_eq!(primary(&["DisplayPort-9", "eDP-1", "DisplayPort-8"]).as_deref(), Some("DisplayPort-9"));
        assert_eq!(primary(&["eDP-1"]), None);
        // The old one goes when Umoja next stores a layout.
        let layout = [at("DisplayPort-8", 0, 2560, true), at("DisplayPort-9", 2560, 2560, false)];
        let xml = with_layout(&xml, &layout, &ports, &exact).unwrap();
        assert!(!xml.contains("DisplayPort-"));
    }

    #[test]
    fn alike_monitors_are_told_apart_by_connector() {
        let twin = |c: &str| spec(c, "DEL", "U27", "0x00000000");
        assert!(!twin("DP-1").same_monitor(&twin("DP-2")));
        assert!(twin("DP-1").same_monitor(&twin("DP-1")));
        assert!(spec("DP-1", "DEL", "U27", "5").same_monitor(&spec("DP-2", "DEL", "U27", "5")));
    }

    #[test]
    fn reads_gnome_layout() {
        let xml = r#"<monitors version="2"><configuration>
          <logicalmonitor><x>0</x><y>0</y><scale>1.5</scale><primary>yes</primary>
            <monitor><monitorspec><connector>eDP-1</connector><vendor>BOE</vendor><product>x</product><serial>1</serial></monitorspec>
              <mode><width>2880</width><height>1800</height><rate>120.000</rate></mode></monitor></logicalmonitor>
          <logicalmonitor><x>1920</x><y>0</y><scale>1</scale><transform><rotation>upside_down</rotation><flipped>no</flipped></transform>
            <monitor><monitorspec><connector>HDMI-1</connector><vendor>DEL</vendor><product>y</product><serial>2</serial></monitorspec>
              <mode><width>3840</width><height>2160</height><rate>60.000</rate></mode></monitor></logicalmonitor>
          <disabled><monitorspec><connector>DP-2</connector><vendor>a</vendor><product>b</product><serial>c</serial></monitorspec></disabled>
        </configuration></monitors>"#;
        let ports = [
            Port { mir: "eDP-1".into(), spec: spec("eDP-1", "BOE", "x", "1") },
            Port { mir: "HDMI-A-1".into(), spec: spec("HDMI-1", "DEL", "y", "2") },
            Port { mir: "DisplayPort-2".into(), spec: spec("DP-2", "a", "b", "c") },
        ];
        let l = layout_for(&parse(xml).unwrap(), &ports, false, None).unwrap();
        assert_eq!((l[0].scale, l[0].primary, l[0].width), (1.5, true, 2880));
        assert_eq!((&*l[1].connector, l[1].rotation, l[1].x), ("HDMI-A-1", "inverted", 1920));
        let yaml = outputs::render_display_yaml(&[l]);
        assert!(yaml.contains("mode: 3840x2160@60.0"));
        assert!(yaml.contains("DisplayPort-2:\n        state: disabled"));
    }
}
