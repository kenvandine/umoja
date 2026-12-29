//! `org.gnome.Mutter.DisplayConfig` for gnome-control-center's Displays panel.
//!
//! Settings › Displays talks to this D-Bus API on GNOME. Implementing it here
//! means the stock panel works unchanged under Umoja: it lists monitors and
//! modes, offers the same fractional scales as mutter (100%–400% in 25%
//! steps), and applies arrangement, scale, rotation and refresh rate.
//!
//! Applying writes Mir's `~/.config/umoja-mir.display` (Mir reloads it live)
//! and, for persistent changes, adds to GNOME's `~/.config/monitors.xml`
//! (gnome_monitors.rs), so the layout carries over between the sessions.

use crate::gnome_monitors::{self, Port, Spec};
use crate::outputs::{self, MonitorConfig};
use crate::tiling::Rect;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_char, c_int};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use tokio::sync::Notify;
use umoja_common::hidpi;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{fdo, interface};

pub const BUS_NAME: &str = "org.gnome.Mutter.DisplayConfig";
pub const OBJECT_PATH: &str = "/org/gnome/Mutter/DisplayConfig";

#[derive(Debug, Clone, PartialEq)]
pub struct OutputState {
    pub name: String,
    /// Logical extents (already divided by scale), as Mir reports them.
    pub rect: Rect,
    pub scale: f64,
    pub refresh: f64,
    pub width_mm: u32,
    pub height_mm: u32,
    /// Degrees clockwise: 0, 90, 180, 270.
    pub orientation: u32,
}

impl OutputState {
    fn pixel_size(&self) -> (u32, u32) {
        let w = (self.rect.w as f64 * self.scale).round() as u32;
        let h = (self.rect.h as f64 * self.scale).round() as u32;
        if self.orientation == 90 || self.orientation == 270 {
            (h, w)
        } else {
            (w, h)
        }
    }
}

static OUTPUTS: LazyLock<Mutex<BTreeMap<i32, OutputState>>> = LazyLock::new(Default::default);
static SERIAL: AtomicU32 = AtomicU32::new(1);
static CHANGED: LazyLock<Notify> = LazyLock::new(Notify::new);
/// The primary picked in Settings › Displays this session, with the set of
/// outputs it was picked for (a hotplug falls back to monitors.xml).
static CHOSEN_PRIMARY: Mutex<Option<(Vec<String>, String)>> = Mutex::new(None);
/// Output id of the primary monitor, or -1; read by the window manager.
static PRIMARY_ID: AtomicI32 = AtomicI32::new(-1);

pub fn output_updated(id: i32, state: OutputState) {
    let mut map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
    if map.get(&id) != Some(&state) {
        map.insert(id, state);
        drop(map);
        changed();
    }
}

/// A monitor's refresh rate, which can change with nothing else about it
/// (shim/monitor_identity.cpp). A monitor not known yet comes with its rate.
pub fn output_refresh_changed(name: &str, hz: f64) {
    if set_refresh(&mut OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()), name, hz) {
        changed();
    }
}

/// True if that changed anything.
fn set_refresh(map: &mut BTreeMap<i32, OutputState>, name: &str, hz: f64) -> bool {
    match map.values_mut().find(|o| o.name == name) {
        Some(o) if o.refresh != hz => {
            o.refresh = hz;
            true
        }
        _ => false,
    }
}

pub fn output_removed(id: i32) {
    if OUTPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id)
        .is_some()
    {
        changed();
    }
}

fn changed() {
    let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let chosen = CHOSEN_PRIMARY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let stored = |names: &[String]| gnome_monitors::stored_primary(names);
    let id = primary_id(&map, chosen.as_ref(), stored).unwrap_or(-1);
    let old = PRIMARY_ID.swap(id, Ordering::SeqCst);
    if old != id {
        tracing::info!(
            primary = map.get(&id).map(|o| o.name.as_str()).unwrap_or("none"),
            "primary monitor"
        );
        // With workspaces only on the primary, windows on the new primary
        // join workspaces and those on the old one go on all of them, as
        // in mutter. Off this thread: output changes come from Mir's window
        // manager callbacks, under the lock the re-check takes.
        if old != -1 {
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(400));
                crate::shell::workspace_settings_changed();
            });
        }
    }
    SERIAL.fetch_add(1, Ordering::SeqCst);
    CHANGED.notify_one();
}

type Props = HashMap<String, OwnedValue>;
type MonitorSpec = (String, String, String, String);
type Mode = (String, i32, i32, f64, f64, Vec<f64>, Props);
type Monitor = (MonitorSpec, Vec<Mode>, Props);
type LogicalMonitor = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, Props);
type MonitorAssignment = (String, String, Props);
type LogicalMonitorConfig = (i32, i32, f64, u32, bool, Vec<MonitorAssignment>);

fn prop<'a>(v: impl Into<Value<'a>>) -> OwnedValue {
    OwnedValue::try_from(v.into()).expect("plain values convert")
}

pub fn mode_id(w: u32, h: u32, rate: f64) -> String {
    format!("{w}x{h}@{rate:.3}")
}

pub fn parse_mode_id(id: &str) -> Option<(u32, u32, f64)> {
    let (size, rate) = id.split_once('@')?;
    let (w, h) = size.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?, rate.parse().ok()?))
}

/// Mutter transform enum <-> Mir orientation.
fn transform_of(degrees: u32) -> u32 {
    match degrees {
        90 => 1,
        180 => 2,
        270 => 3,
        _ => 0,
    }
}

fn rotation_of(transform: u32) -> &'static str {
    match transform {
        1 => "left",
        2 => "inverted",
        3 => "right",
        _ => "normal",
    }
}

/// Modes the kernel advertises for a connector (sysfs lists "WxH" lines).
fn kernel_modes(connector: &str) -> Vec<(u32, u32)> {
    let mut sizes = Vec::new();
    for (w, h, _) in kernel_mode_rates(connector) {
        if !sizes.contains(&(w, h)) {
            sizes.push((w, h));
        }
    }
    sizes
}

/// A connector in `/sys/class/drm`.
struct KernelConnector {
    path: std::path::PathBuf,
    card: String,
    /// The kernel's name ("DP-10").
    name: String,
    /// Mir's name for it ("DisplayPort-8").
    mir: String,
    id: Option<u32>,
    status: String,
}

/// Mir's names for the connectors of each card, given the kernel's in the
/// kernel's order. Mir counts the ports of each type, where the kernel
/// numbers them for good: a dock's monitors get new connectors whenever it is
/// plugged in, so with seven ports built in the first can be "DP-10" to the
/// kernel, but it is "DisplayPort-8" to Mir. Cards after the first add theirs
/// ("DisplayPort-1-1").
fn mir_connector_names(cards: &[Vec<String>]) -> Vec<Vec<String>> {
    cards
        .iter()
        .enumerate()
        .map(|(card, names)| {
            let mut counts: HashMap<&str, u32> = HashMap::new();
            names
                .iter()
                .map(|name| {
                    let kind = name.rsplit_once('-').map_or(name.as_str(), |(k, _)| k);
                    let n = counts.entry(kind).or_default();
                    *n += 1;
                    outputs::mir_port(&match card {
                        0 => format!("{kind}-{n}"),
                        _ => format!("{kind}-{card}-{n}"),
                    })
                })
                .collect()
        })
        .collect()
}

/// Every connector of every card, with the names Mir gives them.
fn kernel_connectors() -> Vec<KernelConnector> {
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).map(|s| s.trim().to_string());
    let mut cards: BTreeMap<u32, Vec<KernelConnector>> = BTreeMap::new();
    for e in std::fs::read_dir("/sys/class/drm").into_iter().flatten().flatten() {
        let file = e.file_name().to_string_lossy().into_owned();
        let Some((card, name)) = file.split_once('-') else {
            continue;
        };
        let Some(number) = card.strip_prefix("card").and_then(|n| n.parse().ok()) else {
            continue;
        };
        cards.entry(number).or_default().push(KernelConnector {
            card: card.to_string(),
            name: name.to_string(),
            mir: String::new(),
            id: read(e.path().join("connector_id")).ok().and_then(|t| t.parse().ok()),
            status: read(e.path().join("status")).unwrap_or_default(),
            path: e.path(),
        });
    }
    for connectors in cards.values_mut() {
        // Mir goes through them as the kernel lists them; by id is the same
        // unless ids were reused.
        let order = drm_connector_ids(&connectors[0].card).unwrap_or_default();
        connectors.sort_by_key(|c| {
            let place = order.iter().position(|id| Some(*id) == c.id);
            (place.unwrap_or(usize::MAX), c.id)
        });
    }
    let names: Vec<Vec<String>> = cards
        .values()
        .map(|c| c.iter().map(|c| c.name.clone()).collect())
        .collect();
    let mir = mir_connector_names(&names).into_iter().flatten();
    let mut all: Vec<KernelConnector> = cards.into_values().flatten().collect();
    for (c, name) in all.iter_mut().zip(mir) {
        c.mir = name;
    }
    all
}

/// The kernel's connector for one of Mir's. Hybrid laptops have the same port
/// name on both GPUs (DP-1 on the Intel and the NVIDIA card); only a connected
/// one is the screen. Falls back on the kernel's number, in case Mir left a
/// card out and so counts the cards differently.
fn find_connector<'a>(all: &'a [KernelConnector], mir: &str) -> Option<&'a KernelConnector> {
    let live = || all.iter().filter(|c| c.status != "disconnected");
    live()
        .find(|c| c.mir == mir)
        .or_else(|| live().find(|c| c.name == mir || outputs::mir_port(&c.name) == mir))
}

/// Mir's name for a connected kernel connector ("DP-10").
pub(crate) fn mir_name_of(kernel: &str) -> Option<String> {
    kernel_connectors()
        .into_iter()
        .find(|c| c.name == kernel && c.status == "connected")
        .map(|c| c.mir)
}

/// Mutter's words for the monitors seen so far, by product code and serial
/// number.
/// None where two monitors share the numbers (same model, serial 0, told apart
/// only by the text of their serial): Mir's name for them can't tell which is which.
static SEEN: Mutex<BTreeMap<(u16, u32), Option<hidpi::MonitorIdentity>>> = Mutex::new(BTreeMap::new());

/// Like `ports`, to look up a layout for these outputs from Mir's callbacks:
/// reading an EDID can wait for the kernel to finish with a dock that was
/// just plugged in, so only do it for a monitor not seen before. The kernel's
/// connector names are left out.
pub(crate) fn ports_of(on: &[String]) -> Vec<Port> {
    let known = MONITORS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let port = |(mir, monitor): (&String, &String)| {
        let id = seen.get(&monitor_numbers(monitor)?)?.clone()?;
        let spec = Spec {
            connector: String::new(),
            vendor: id.vendor,
            product: id.product,
            serial: id.serial,
        };
        spec.has_serial().then(|| Port { mir: mir.clone(), spec })
    };
    let all: Option<Vec<Port>> = known.iter().map(port).collect();
    match all {
        Some(all) if on.iter().all(|n| known.contains_key(n)) => all,
        _ => ports(),
    }
}

/// The connected monitors, by Mir's name for their connector and by mutter's
/// name for them.
pub(crate) fn ports() -> Vec<Port> {
    let known = MONITORS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    kernel_connectors()
        .into_iter()
        .filter(|c| c.status == "connected")
        .map(|c| {
            let id = std::fs::read(c.path.join("edid")).ok().and_then(|e| hidpi::edid_identity(&e));
            let mir = id.as_ref().and_then(|id| mir_name_for(&known, id)).unwrap_or(c.mir);
            if let Some(id) = &id {
                let key = (id.product_code, id.serial_number);
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                match seen.get(&key) {
                    Some(Some(other)) if other != id => {
                        seen.insert(key, None);
                    }
                    Some(_) => {}
                    None => {
                        seen.insert(key, Some(id.clone()));
                    }
                }
            }
            let unknown = || "unknown".to_string();
            let (vendor, product, serial) = id
                .map(|id| (id.vendor, id.product, id.serial))
                .unwrap_or_else(|| (unknown(), unknown(), unknown()));
            Port { mir, spec: Spec { connector: outputs::gnome_connector(&c.name), vendor, product, serial } }
        })
        .collect()
}

/// The product code and serial number in one of MONITORS
/// (shim/monitor_identity.cpp: ".../product code/serial/number").
fn monitor_numbers(monitor: &str) -> Option<(u16, u32)> {
    let mut parts = monitor.rsplit('/');
    let number = parts.next()?.parse().ok()?;
    Some((parts.nth(1)?.parse().ok()?, number))
}

/// The connector Mir has a monitor on, going by what Mir read from it.
fn mir_name_for(known: &Monitors, id: &hidpi::MonitorIdentity) -> Option<String> {
    let mut found = known
        .iter()
        .filter(|(_, monitor)| monitor_numbers(monitor) == Some((id.product_code, id.serial_number)));
    let (name, _) = found.next()?;
    found.next().is_none().then(|| name.clone())
}

/// The rate of the kernel's mode that a config means.
pub(crate) fn exact_rate(c: &MonitorConfig) -> f64 {
    nearest_rate(&kernel_mode_rates(&c.connector), c)
}

fn nearest_rate(modes: &[(u32, u32, f64)], c: &MonitorConfig) -> f64 {
    modes
        .iter()
        .filter(|(w, h, rate)| (*w, *h) == (c.width, c.height) && (rate - c.rate).abs() < 0.1)
        .map(|m| m.2)
        .min_by(|a, b| (a - c.rate).abs().total_cmp(&(b - c.rate).abs()))
        .unwrap_or(c.rate)
}

/// Every mode of a connector with its refresh rate, preferred first. The
/// rates come from the DRM connector (sysfs only has sizes); without access
/// to it each size is listed once at 60 Hz.
fn kernel_mode_rates(connector: &str) -> Vec<(u32, u32, f64)> {
    let all = kernel_connectors();
    let Some(c) = find_connector(&all, connector) else {
        return Vec::new();
    };
    if let Some(modes) = c.id.and_then(|id| drm_modes(&c.card, id))
        && !modes.is_empty()
    {
        return modes;
    }
    let mut modes = Vec::new();
    if let Ok(text) = std::fs::read_to_string(c.path.join("modes")) {
        for line in text.lines() {
            if let Some((w, h)) = line.trim().trim_end_matches('i').split_once('x')
                && let (Ok(w), Ok(h)) = (w.parse(), h.parse())
                && !modes.iter().any(|m: &(u32, u32, f64)| (m.0, m.1) == (w, h))
            {
                modes.push((w, h, 60.0));
            }
        }
    }
    modes
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct DrmModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct DrmGetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmCardResources {
    fb_ptr: u64,
    crtc_ptr: u64,
    connector_ptr: u64,
    encoder_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
const DRM_MODE_FLAG_INTERLACE: u32 = 1 << 4;
const DRM_MODE_FLAG_DBLSCAN: u32 = 1 << 5;

/// _IOWR('d', nr, T)
fn drm_iowr<T>(nr: libc::c_ulong) -> libc::c_ulong {
    let size = std::mem::size_of::<T>() as libc::c_ulong;
    (3 << 30) | (size << 16) | ((b'd' as libc::c_ulong) << 8) | nr
}

/// DRM_IOCTL_MODE_GETCONNECTOR
fn getconnector_request() -> libc::c_ulong {
    drm_iowr::<DrmGetConnector>(0xA7)
}

fn open_card(card: &str) -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(format!("/dev/dri/{card}"))
        .inspect_err(|e| tracing::warn!(card, error = %e, "cannot open DRM node"))
        .ok()
}

/// A card's connector ids in the kernel's order (DRM_IOCTL_MODE_GETRESOURCES).
/// Read-only, and doesn't probe the monitors.
fn drm_connector_ids(card: &str) -> Option<Vec<u32>> {
    use std::os::fd::AsRawFd;
    let file = open_card(card)?;
    let req = drm_iowr::<DrmCardResources>(0xA0);
    let mut count = 0;
    // The count first, then the list; again if more came in between.
    for _ in 0..4 {
        let mut ids = vec![0u32; count];
        let mut arg = DrmCardResources {
            connector_ptr: ids.as_mut_ptr() as u64,
            count_connectors: count as u32,
            ..Default::default()
        };
        // SAFETY: connector_ptr has room for count_connectors ids, and the
        // other counts are 0, so nothing else is written.
        if unsafe { libc::ioctl(file.as_raw_fd(), req, &mut arg) } != 0 {
            return None;
        }
        let now = arg.count_connectors as usize;
        if count > 0 && now <= count {
            ids.truncate(now);
            return Some(ids);
        }
        if now == 0 {
            return Some(Vec::new());
        }
        count = now;
    }
    None
}

fn mode_rate(m: &DrmModeInfo) -> f64 {
    let (h, v) = (m.htotal as f64, m.vtotal as f64);
    if h == 0.0 || v == 0.0 {
        return m.vrefresh as f64;
    }
    let mut rate = m.clock as f64 * 1000.0 / (h * v);
    if m.flags & DRM_MODE_FLAG_INTERLACE != 0 {
        rate *= 2.0;
    }
    if m.flags & DRM_MODE_FLAG_DBLSCAN != 0 {
        rate /= 2.0;
    }
    if m.vscan > 1 {
        rate /= m.vscan as f64;
    }
    rate
}

/// The connector's modes straight from the kernel, read-only (no DRM master
/// needed). Preferred mode first, then largest and fastest.
fn drm_modes(card: &str, connector_id: u32) -> Option<Vec<(u32, u32, f64)>> {
    use std::os::fd::AsRawFd;
    let file = open_card(card)?;
    let fd = file.as_raw_fd();
    let req = getconnector_request();
    let mut arg = DrmGetConnector {
        connector_id,
        ..Default::default()
    };
    // First call asks for the count, the second fills the list. The mode
    // list can change between the two (hotplug), so retry once.
    for _ in 0..2 {
        arg.count_modes = 0;
        arg.modes_ptr = 0;
        arg.count_props = 0;
        arg.count_encoders = 0;
        arg.props_ptr = 0;
        arg.prop_values_ptr = 0;
        arg.encoders_ptr = 0;
        // SAFETY: arg is a valid drm_mode_get_connector for this ioctl.
        if unsafe { libc::ioctl(fd, req, &mut arg) } != 0 {
            tracing::warn!(card, connector_id, error = %std::io::Error::last_os_error(), "GETCONNECTOR failed");
            return None;
        }
        let n = arg.count_modes as usize;
        let mut list = vec![DrmModeInfo::default(); n.max(1)];
        // The first call left the property and encoder counts filled in; with
        // null pointers the kernel would try to copy them out (EFAULT).
        arg.count_props = 0;
        arg.count_encoders = 0;
        arg.props_ptr = 0;
        arg.prop_values_ptr = 0;
        arg.encoders_ptr = 0;
        arg.modes_ptr = list.as_mut_ptr() as u64;
        arg.count_modes = n as u32;
        // SAFETY: modes_ptr points to room for count_modes mode infos.
        if unsafe { libc::ioctl(fd, req, &mut arg) } != 0 {
            return None;
        }
        if arg.count_modes as usize > n {
            continue;
        }
        list.truncate(arg.count_modes as usize);
        let mut out: Vec<(bool, u32, u32, f64)> = Vec::new();
        for m in &list {
            if m.flags & DRM_MODE_FLAG_INTERLACE != 0 {
                continue;
            }
            let (w, h) = (m.hdisplay as u32, m.vdisplay as u32);
            let rate = mode_rate(m);
            if !out.iter().any(|o| (o.1, o.2) == (w, h) && (o.3 - rate).abs() < 0.01) {
                out.push((m.kind & DRM_MODE_TYPE_PREFERRED != 0, w, h, rate));
            }
        }
        // Preferred first, then the kernel's order (already by size).
        out.sort_by_key(|o| !o.0);
        return Some(out.into_iter().map(|o| (o.1, o.2, o.3)).collect());
    }
    None
}

/// Bumped on every monitor change (input capture zones follow it).
pub fn layout_serial() -> u32 {
    SERIAL.load(Ordering::SeqCst)
}

/// The connected outputs, by output id (screen casts pick monitors by name).
pub fn outputs() -> BTreeMap<i32, OutputState> {
    OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The primary monitor's output id, or -1 with no outputs.
pub fn primary_output_id() -> i32 {
    PRIMARY_ID.load(Ordering::SeqCst)
}

/// The primary monitor's name, for the X11 primary output (Mir patch 3035);
/// exported by build.rs's linker flags. Games start on that output and offer
/// its resolutions. Writes a NUL-terminated name and returns 1, or returns 0
/// when there is none, or it doesn't fit.
///
/// # Safety
/// `name` must point to `size` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mir_primary_output_hook(name: *mut c_char, size: usize) -> c_int {
    let primary = std::panic::catch_unwind(|| {
        let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&primary_output_id()).map(|o| o.name.clone())
    });
    let Ok(Some(primary)) = primary else { return 0 };
    if name.is_null() || primary.is_empty() || primary.len() >= size {
        return 0;
    }
    // SAFETY: the caller gives `size` bytes, and the name and its NUL fit.
    unsafe {
        std::ptr::copy_nonoverlapping(primary.as_ptr(), name.cast::<u8>(), primary.len());
        name.add(primary.len()).write(0);
    }
    1
}

fn connected_names(map: &BTreeMap<i32, OutputState>) -> Vec<String> {
    let mut names: Vec<String> = map.values().map(|o| o.name.clone()).collect();
    names.sort_unstable();
    names
}

/// Pick the primary as mutter does: the one chosen in Settings for these
/// outputs, else the one stored in monitors.xml for them, else the built-in
/// panel, else the monitor at the origin.
fn primary_id(
    map: &BTreeMap<i32, OutputState>,
    chosen: Option<&(Vec<String>, String)>,
    stored: impl FnOnce(&[String]) -> Option<String>,
) -> Option<i32> {
    let names = connected_names(map);
    let by_name = |name: &str| {
        map.iter()
            .find(|(_, o)| o.name == name)
            .map(|(id, _)| *id)
    };
    chosen
        .filter(|(set, _)| *set == names)
        .and_then(|(_, name)| by_name(name))
        .or_else(|| stored(&names).and_then(|n| by_name(&n)))
        .or_else(|| {
            map.iter()
                .find(|(_, o)| hidpi::is_builtin_connector(&o.name))
                .map(|(id, _)| *id)
        })
        .or_else(|| {
            map.iter()
                .find(|(_, o)| {
                    o.rect.x <= 0 && o.rect.y <= 0 && o.rect.right() > 0 && o.rect.bottom() > 0
                })
                .map(|(id, _)| *id)
        })
        .or_else(|| map.keys().next().copied())
}

fn current_state() -> (u32, Vec<Monitor>, Vec<LogicalMonitor>, Props) {
    let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let primary = Some(primary_output_id()).filter(|id| map.contains_key(id));
    let mut monitors = Vec::new();
    let mut logical = Vec::new();
    for (id, o) in &map {
        let spec: MonitorSpec = (
            outputs::gnome_connector(&o.name),
            "unknown".into(),
            o.name.clone(),
            "unknown".into(),
        );
        let (cw, ch) = o.pixel_size();
        let builtin = hidpi::is_builtin_connector(&o.name);
        let mut listed = kernel_mode_rates(&o.name);
        // The mode on screen: this size at the nearest listed rate, or
        // exactly what Mir reports when the kernel doesn't list it.
        let cur = listed
            .iter()
            .enumerate()
            .filter(|(_, m)| (m.0, m.1) == (cw, ch))
            .min_by(|a, b| {
                (a.1.2 - o.refresh)
                    .abs()
                    .total_cmp(&(b.1.2 - o.refresh).abs())
            })
            .map(|(i, _)| i);
        match cur {
            Some(i) => listed[i].2 = o.refresh,
            None => listed.insert(0, (cw, ch, o.refresh)),
        }
        let cur = cur.unwrap_or(0);
        let modes: Vec<Mode> = listed
            .iter()
            .enumerate()
            .map(|(i, &(w, h, rate))| {
                let mut props = Props::new();
                props.insert("is-current".into(), prop(i == cur));
                // The kernel lists the preferred mode first.
                props.insert("is-preferred".into(), prop(i == 0));
                (
                    mode_id(w, h, rate),
                    w as i32,
                    h as i32,
                    rate,
                    hidpi::preferred_scale(w, h, o.width_mm, o.height_mm, builtin),
                    hidpi::supported_scales(w, h),
                    props,
                )
            })
            .collect();
        let mut mprops = Props::new();
        mprops.insert("is-builtin".into(), prop(builtin));
        mprops.insert(
            "display-name".into(),
            prop(if builtin {
                "Built-in display".to_string()
            } else {
                o.name.clone()
            }),
        );
        mprops.insert("width-mm".into(), prop(o.width_mm as i32));
        mprops.insert("height-mm".into(), prop(o.height_mm as i32));
        monitors.push((spec.clone(), modes, mprops));
        logical.push((
            o.rect.x,
            o.rect.y,
            o.scale,
            transform_of(o.orientation),
            Some(*id) == primary,
            vec![spec],
            Props::new(),
        ));
    }
    let mut props = Props::new();
    props.insert("layout-mode".into(), prop(1u32)); // logical
    props.insert("supports-changing-layout-mode".into(), prop(false));
    props.insert("global-scale-required".into(), prop(false));
    props.insert("legacy-ui-scaling-factor".into(), prop(1i32));
    (SERIAL.load(Ordering::SeqCst), monitors, logical, props)
}

/// Turn an ApplyMonitorsConfig request into per-output configs.
pub fn configs_from_request(logical: &[LogicalMonitorConfig]) -> fdo::Result<Vec<MonitorConfig>> {
    let mut out = Vec::new();
    for (x, y, scale, transform, primary, monitors) in logical {
        if !(hidpi::MIN_SCALE..=hidpi::MAX_SCALE).contains(scale) {
            return Err(fdo::Error::InvalidArgs(format!(
                "scale {scale} out of range"
            )));
        }
        for (connector, mode, _) in monitors {
            let (width, height, rate) = parse_mode_id(mode)
                .ok_or_else(|| fdo::Error::InvalidArgs(format!("bad mode id {mode}")))?;
            if !hidpi::supported_scales(width, height)
                .iter()
                .any(|s| (s - scale).abs() < 0.01)
            {
                return Err(fdo::Error::InvalidArgs(format!(
                    "scale {scale} not supported for {mode}"
                )));
            }
            out.push(MonitorConfig {
                connector: outputs::mir_connector(connector),
                x: *x,
                y: *y,
                scale: *scale,
                width,
                height,
                rate,
                rotation: rotation_of(*transform),
                primary: *primary,
                enabled: true,
            });
        }
    }
    if out.is_empty() {
        return Err(fdo::Error::InvalidArgs("no monitors enabled".into()));
    }
    // Monitors left out of the request are switched off, as in mutter.
    let known: Vec<String> = OUTPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .map(|o| o.name.clone())
        .collect();
    for name in known {
        if !out.iter().any(|c| c.connector == name) {
            out.push(MonitorConfig {
                connector: name,
                enabled: false,
                ..Default::default()
            });
        }
    }
    Ok(out)
}

/// Connectors the `default` layout of a `.display` file configures, and
/// whether each is switched on. Only reads the shape umoja-mir writes
/// (outputs at six spaces under a card, their keys at eight).
fn default_layout_outputs(yaml: &str) -> Option<Vec<(String, bool)>> {
    let mut lines = yaml.lines().skip_while(|l| l.trim_end() != "  default:");
    lines.next()?;
    let mut names: Vec<(String, bool)> = Vec::new();
    for l in lines {
        if l.starts_with("  ") && !l.starts_with("   ") {
            break; // next layout
        }
        if let Some(rest) = l.strip_prefix("      ")
            && !rest.starts_with(' ')
            && let Some(name) = rest.trim_end().strip_suffix(':')
        {
            names.push((name.to_string(), true));
        } else if l.trim() == "state: disabled"
            && let Some(last) = names.last_mut()
        {
            last.1 = false;
        }
    }
    Some(names)
}

/// When a monitor the saved layout doesn't know about is connected (a new
/// monitor, or one on a second GPU), Mir leaves it at 0,0 on top of the
/// others, which looks like mirroring. Like mutter, put new monitors to the
/// right of the known ones and keep everything else where it is.
fn place_new_outputs(
    map: &BTreeMap<i32, OutputState>,
    listed: &[(String, bool)],
) -> Option<Vec<MonitorConfig>> {
    let is_listed = |name: &str| listed.iter().any(|(n, _)| n == name);
    let (known, new): (Vec<&OutputState>, Vec<&OutputState>) =
        map.values().partition(|o| is_listed(&o.name));
    if new.is_empty() {
        return None;
    }
    let config = |o: &OutputState, x: i32, y: i32| {
        let (width, height) = o.pixel_size();
        MonitorConfig {
            connector: o.name.clone(),
            x,
            y,
            scale: o.scale,
            width,
            height,
            rate: o.refresh,
            rotation: rotation_of(transform_of(o.orientation)),
            primary: false,
            enabled: true,
        }
    };
    let mut out: Vec<MonitorConfig> = known.iter().map(|o| config(o, o.rect.x, o.rect.y)).collect();
    let mut right = known.iter().map(|o| o.rect.x + o.rect.w).max().unwrap_or(0);
    let top = known.iter().map(|o| o.rect.y).min().unwrap_or(0);
    for o in new {
        out.push(config(o, right, top));
        right += o.rect.w;
    }
    // Keep monitors the file switched off switched off.
    for (name, enabled) in listed {
        if !enabled && !out.iter().any(|c| &c.connector == name) {
            out.push(MonitorConfig {
                connector: name.clone(),
                enabled: false,
                ..Default::default()
            });
        }
    }
    Some(out)
}

/// Rewrite the `.display` file if a connected monitor is missing from it.
/// Mir reloads the file and moves the monitor. No file means Mir's own
/// side-by-side default is already in charge.
fn ensure_new_outputs_placed(display_file: &str) -> bool {
    let path = outputs::config_dir().join(display_file);
    let Ok(yaml) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Some(listed) = default_layout_outputs(&yaml) else {
        return false;
    };
    let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(configs) = place_new_outputs(&map, &listed) else {
        return false;
    };
    match std::fs::write(&path, outputs::render_display_yaml(std::slice::from_ref(&configs))) {
        Ok(()) => {
            tracing::info!(
                outputs = ?configs.iter().map(|c| (&c.connector, c.x, c.y)).collect::<Vec<_>>(),
                "placed new monitors to the right of the saved layout"
            );
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "could not update display config");
            false
        }
    }
}

/// Connector -> monitor (vendor, model and serial number).
type Monitors = BTreeMap<String, String>;

/// The connected monitors that can be told apart (shim/monitor_identity.cpp).
static MONITORS: Mutex<Monitors> = Mutex::new(BTreeMap::new());

fn parse_monitors(lines: &str) -> Monitors {
    lines
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(connector, monitor)| (connector.to_string(), monitor.to_string()))
        .collect()
}

pub fn monitors_identified(lines: &str) {
    let now = parse_monitors(lines);
    let before = std::mem::replace(&mut *MONITORS.lock().unwrap_or_else(|e| e.into_inner()), now.clone());
    if before != now {
        changed(); // the stored primary goes by the monitors
    }
}

/// Old connector -> new, for monitors that `saved` has on another connector
/// than they are on now. An entry in the way of a new name gets a name that
/// became free, so that no two end up the same.
fn moved_monitors(saved: &Monitors, now: &Monitors) -> Monitors {
    let mut moved = Monitors::new();
    for (connector, monitor) in now {
        if saved.get(connector) != Some(monitor)
            && let Some((old, _)) = saved.iter().find(|(_, m)| *m == monitor)
        {
            moved.insert(old.clone(), connector.clone());
        }
    }
    let taken: Vec<String> = moved.values().filter(|n| !moved.contains_key(*n)).cloned().collect();
    let free: Vec<String> =
        moved.keys().filter(|o| !moved.values().any(|n| n == *o)).cloned().collect();
    moved.extend(taken.into_iter().zip(free));
    moved
}

/// A `.display` file with its connectors renamed.
fn rename_in_display(yaml: &str, moved: &Monitors) -> String {
    let mut out = String::with_capacity(yaml.len());
    for line in yaml.lines() {
        let name = line.trim().strip_suffix(':').unwrap_or("");
        match moved.get(name) {
            Some(new) => out.push_str(&line.replace(name, new)),
            None => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// Which monitor each connector in the saved layout stands for.
fn monitors_file(display_file: &str) -> std::path::PathBuf {
    outputs::config_dir().join(format!("{display_file}.monitors"))
}

/// The saved layout was written for the connectors as they are now.
pub(crate) fn forget_monitors(display_file: &str) {
    let _ = std::fs::remove_file(monitors_file(display_file));
}

/// Keep the saved layout with the monitors it is for. The files name
/// connectors, and a dock's monitors can come back on other ones: without
/// this they would count as new, and lose their place, mode and scale. True
/// if the layout file was rewritten.
fn follow_moved_monitors(display_file: &str) -> bool {
    let now = MONITORS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if now.is_empty() {
        return false;
    }
    let file = monitors_file(display_file);
    let saved = parse_monitors(&std::fs::read_to_string(&file).unwrap_or_default());
    let moved = moved_monitors(&saved, &now);
    let name = |n: &String| moved.get(n).unwrap_or(n).clone();
    let mut keep: Monitors = saved.iter().map(|(c, m)| (name(c), m.clone())).collect();
    keep.extend(now);
    if keep == saved {
        return false;
    }
    let mut rewritten = false;
    if !moved.is_empty() {
        tracing::info!(?moved, "monitors came back on other connectors");
        let dir = outputs::config_dir();
        let rename = |path: std::path::PathBuf, f: fn(&str, &Monitors) -> String| {
            let Ok(text) = std::fs::read_to_string(&path) else {
                return false;
            };
            std::fs::write(&path, f(&text, &moved))
                .inspect_err(|e| tracing::warn!(error = %e, "could not update display config"))
                .is_ok()
        };
        rename(lid_open_file(display_file), rename_in_display);
        rewritten = rename(dir.join(display_file), rename_in_display);
        let rename_chosen = |chosen: &mut Option<(Vec<String>, String)>| {
            if let Some((set, primary)) = chosen {
                *set = set.iter().map(name).collect();
                set.sort_unstable();
                *primary = name(primary);
            }
        };
        rename_chosen(&mut CHOSEN_PRIMARY.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(hidden) = HIDDEN_PANEL.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            rename_chosen(&mut hidden.chosen);
        }
    }
    gnome_monitors::monitors_moved();
    let lines: String = keep.iter().map(|(c, m)| format!("{c}\t{m}\n")).collect();
    if let Err(e) = std::fs::write(&file, lines) {
        tracing::warn!(error = %e, "could not save which monitor is where");
    }
    rewritten
}

/// The built-in panel, while it is off because the lid is closed.
struct HiddenPanel {
    panels: Vec<MonitorConfig>,
    /// CHOSEN_PRIMARY from before, to go back to.
    chosen: Option<(Vec<String>, String)>,
}

static HIDDEN_PANEL: Mutex<Option<HiddenPanel>> = Mutex::new(None);

/// Where the layout from before the lid closed is kept, so that it also comes
/// back if the session ends meanwhile.
fn lid_open_file(display_file: &str) -> std::path::PathBuf {
    outputs::config_dir().join(format!("{display_file}.lid-open"))
}

/// The lid opened or closed (lid.rs).
pub fn lid_changed() {
    CHANGED.notify_one();
}

/// Whether the built-in panel should be off: the lid is closed and there is
/// another monitor to use.
pub fn lid_hides_panel() -> bool {
    crate::lid::closed() && connected_connectors().iter().any(|c| !is_builtin(c))
}

/// `configs` with the panel listed as off, if the lid has it off. Mir
/// switches on a monitor that the layout doesn't mention.
fn with_hidden_panel(mut configs: Vec<MonitorConfig>) -> Vec<MonitorConfig> {
    if let Some(hidden) = HIDDEN_PANEL.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        for p in &hidden.panels {
            if !configs.iter().any(|c| c.connector == p.connector) {
                configs.push(MonitorConfig {
                    connector: p.connector.clone(),
                    enabled: false,
                    ..Default::default()
                });
            }
        }
    }
    configs
}

/// `configs` with the panel back on, right of the other monitors: what to
/// keep of a layout chosen in Settings while the lid is closed.
pub(crate) fn with_panel_on(mut configs: Vec<MonitorConfig>, panels: &[MonitorConfig]) -> Vec<MonitorConfig> {
    let logical_width = |c: &MonitorConfig| c.logical_size().0;
    configs.retain(|c| !panels.iter().any(|p| p.connector == c.connector));
    let mut x = configs.iter().filter(|c| c.enabled).map(|c| c.x + logical_width(c)).max().unwrap_or(0);
    for p in panels {
        configs.push(MonitorConfig { x, y: 0, primary: false, ..p.clone() });
        x += logical_width(p);
    }
    configs
}

/// What each monitor shows now.
fn current_config(o: &OutputState, primary: bool) -> MonitorConfig {
    let (width, height) = o.pixel_size();
    MonitorConfig {
        connector: o.name.clone(),
        x: o.rect.x,
        y: o.rect.y,
        scale: o.scale,
        width,
        height,
        rate: o.refresh,
        rotation: rotation_of(transform_of(o.orientation)),
        primary,
        enabled: true,
    }
}

/// The layout for a closed lid, as (monitors that stay on, panels to switch
/// off). The rest keep their arrangement, moved to start at 0,0; one of them
/// is primary: the one that was, else the leftmost. None when the panel is
/// already off, or is the only monitor on.
fn lid_closed_layout(
    map: &BTreeMap<i32, OutputState>,
    primary: i32,
) -> Option<(Vec<MonitorConfig>, Vec<MonitorConfig>)> {
    let (panels, mut on): (Vec<MonitorConfig>, Vec<MonitorConfig>) = map
        .iter()
        .map(|(id, o)| current_config(o, *id == primary))
        .partition(|c| is_builtin(&c.connector));
    if panels.is_empty() || on.is_empty() {
        return None;
    }
    let left = on.iter().map(|c| c.x).min()?;
    let top = on.iter().map(|c| c.y).min()?;
    for c in &mut on {
        c.x -= left;
        c.y -= top;
    }
    if !on.iter().any(|c| c.primary) {
        on.iter_mut().min_by_key(|c| (c.x, c.y))?.primary = true;
    }
    Some((on, panels))
}

/// True if the saved layout has the panels off and a place for each monitor
/// that stays on.
fn layout_has_panels_off(yaml: &str, on: &[MonitorConfig], panels: &[MonitorConfig]) -> bool {
    let Some(listed) = default_layout_outputs(yaml) else {
        return false;
    };
    let state = |c: &MonitorConfig| {
        listed.iter().find(|(name, _)| *name == c.connector).map(|(_, enabled)| *enabled)
    };
    panels.iter().all(|p| state(p) == Some(false)) && on.iter().all(|c| state(c).is_some())
}

/// Switch the built-in panel off while the lid is closed and another monitor
/// is connected, and back on after, as mutter does: otherwise windows, the
/// login screen and the unlock prompt can be where nobody sees them. True if
/// the layout file was rewritten, so more changes are on the way.
fn sync_lid(display_file: &str) -> bool {
    let path = outputs::config_dir().join(display_file);
    let saved = lid_open_file(display_file);
    if lid_hides_panel() {
        let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some((on, panels)) = lid_closed_layout(&map, primary_output_id()) else {
            return false;
        };
        let mut hidden = HIDDEN_PANEL.lock().unwrap_or_else(|e| e.into_inner());
        if hidden.is_none() {
            // Without a copy to go back to, leave the panel on.
            let before = std::fs::read_to_string(&path).unwrap_or_else(|_| {
                let all: Vec<_> = map.values().map(|o| current_config(o, false)).collect();
                outputs::render_display_yaml(&[all])
            });
            if let Err(e) = std::fs::write(&saved, before) {
                tracing::warn!(error = %e, "lid closed: could not save the display layout");
                return false;
            }
            let mut chosen = CHOSEN_PRIMARY.lock().unwrap_or_else(|e| e.into_inner());
            let mut names: Vec<String> = on.iter().map(|c| c.connector.clone()).collect();
            names.sort_unstable();
            let before = chosen.clone();
            // Unless there is a choice for just these monitors already.
            if gnome_monitors::stored_primary(&names).is_none()
                && let Some(p) = on.iter().find(|c| c.primary)
            {
                *chosen = Some((names, p.connector.clone()));
            }
            *hidden = Some(HiddenPanel { panels, chosen: before });
        } else if std::fs::read_to_string(&path).is_ok_and(|y| layout_has_panels_off(&y, &on, &panels)) {
            // Written already, and Mir is yet to apply it. Where the monitors
            // are now is not what to save: at login a dock's monitors can come
            // back on other connectors, where they are at 0,0 at their default
            // rate until Mir loads the layout that was just renamed for them.
            return true;
        }
        drop(hidden);
        let configs = with_hidden_panel(on);
        return match std::fs::write(&path, outputs::render_display_yaml(&[configs])) {
            Ok(()) => {
                tracing::info!("lid closed: built-in panel off");
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "lid closed: could not write the display layout");
                false
            }
        };
    }
    let Some(hidden) = HIDDEN_PANEL.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return false;
    };
    *CHOSEN_PRIMARY.lock().unwrap_or_else(|e| e.into_inner()) = hidden.chosen;
    restore_lid_open_layout(display_file)
}

/// Put back the layout from before the lid closed, if there is one. Also at
/// start, for a session that ended with the lid closed.
pub fn restore_lid_open_layout(display_file: &str) -> bool {
    let saved = lid_open_file(display_file);
    let Ok(yaml) = std::fs::read_to_string(&saved) else {
        return false;
    };
    // Written in place: Mir watches the file.
    if let Err(e) = std::fs::write(outputs::config_dir().join(display_file), yaml) {
        tracing::warn!(error = %e, "could not restore the display layout");
        return false;
    }
    let _ = std::fs::remove_file(&saved);
    tracing::info!("built-in panel back on");
    true
}

/// The login screen's arrangement: every screen side by side, top-aligned,
/// built-in panel first, at the scales Mir already uses. `None` when they
/// already are (or there is only one).
fn greeter_layout(map: &BTreeMap<i32, OutputState>) -> Option<Vec<MonitorConfig>> {
    if map.len() < 2 {
        return None;
    }
    let mut outs: Vec<&OutputState> = map.values().collect();
    outs.sort_by(|a, b| {
        hidpi::is_builtin_connector(&b.name)
            .cmp(&hidpi::is_builtin_connector(&a.name))
            .then(a.name.cmp(&b.name))
    });
    let mut x = 0;
    let mut in_place = true;
    let mut configs = Vec::new();
    for o in outs {
        in_place &= o.rect.x == x && o.rect.y == 0;
        let (width, height) = o.pixel_size();
        configs.push(MonitorConfig {
            connector: o.name.clone(),
            x,
            y: 0,
            scale: o.scale,
            width,
            height,
            rate: o.refresh,
            rotation: rotation_of(transform_of(o.orientation)),
            primary: false,
            enabled: true,
        });
        x += o.rect.w;
    }
    (!in_place).then_some(configs)
}

/// Whether the greeter's arrangement is in place: Mir has reported at least
/// `expected` screens and they already sit side by side.
pub fn greeter_layout_settled(expected: usize) -> bool {
    let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
    let panel_to_go = map.values().any(|o| is_builtin(&o.name)) && lid_hides_panel();
    !map.is_empty() && map.len() >= expected && !panel_to_go && greeter_layout(&map).is_none()
}

/// On the login screen, put the screens side by side, as GDM does (Mir's
/// own default mirrors them, so a wide monitor showed the laptop-sized
/// login screen in its corner). Uses the names Mir reports, which only it
/// knows (ports are numbered per card: "DisplayPort-1-1").
pub fn start_greeter(display_file: &'static str) {
    crate::session::RUNTIME.spawn(async move {
        loop {
            CHANGED.notified().await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if sync_lid(display_file) {
                continue; // back here when the screens have changed
            }
            let map = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let Some(configs) = greeter_layout(&map).map(with_hidden_panel) else {
                continue;
            };
            let path = outputs::config_dir().join(display_file);
            match std::fs::write(&path, outputs::render_display_yaml(std::slice::from_ref(&configs))) {
                Ok(()) => tracing::info!(
                    outputs = ?configs.iter().map(|c| (&c.connector, c.x)).collect::<Vec<_>>(),
                    "greeter: screens side by side"
                ),
                Err(e) => tracing::warn!(error = %e, "greeter: could not write display layout"),
            }
        }
    });
}

/// The primary monitor of a layout, with the set of monitors it is for.
fn chosen_in(configs: &[MonitorConfig]) -> Option<(Vec<String>, String)> {
    let primary = configs.iter().find(|c| c.enabled && c.primary)?;
    let mut set: Vec<String> =
        configs.iter().filter(|c| c.enabled).map(|c| c.connector.clone()).collect();
    set.sort_unstable();
    Some((set, primary.connector.clone()))
}

pub struct DisplayConfig {
    display_file: &'static str,
}

#[interface(name = "org.gnome.Mutter.DisplayConfig")]
impl DisplayConfig {
    async fn get_current_state(&self) -> (u32, Vec<Monitor>, Vec<LogicalMonitor>, Props) {
        current_state()
    }

    /// method: 0 verify, 1 temporary, 2 persistent.
    async fn apply_monitors_config(
        &self,
        serial: u32,
        method: u32,
        logical_monitors: Vec<LogicalMonitorConfig>,
        _properties: Props,
    ) -> fdo::Result<()> {
        if serial != SERIAL.load(Ordering::SeqCst) {
            return Err(fdo::Error::AccessDenied(
                "The requested configuration is based on stale information".into(),
            ));
        }
        let configs = configs_from_request(&logical_monitors)?;
        if method == 0 {
            return Ok(());
        }
        // GNOME's file first: if it is the newer one it is imported at login.
        if method == 2 {
            let mut layouts = vec![configs.clone()];
            // With the lid closed, Settings doesn't know of the panel. Keep it
            // in what is stored, and for when the lid opens.
            if let Some(hidden) = HIDDEN_PANEL.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                let keep = with_panel_on(configs.clone(), &hidden.panels);
                hidden.chosen = chosen_in(&keep);
                std::fs::write(
                    lid_open_file(self.display_file),
                    outputs::render_display_yaml(std::slice::from_ref(&keep)),
                )
                .map_err(|e| fdo::Error::Failed(e.to_string()))?;
                layouts.push(keep);
            }
            gnome_monitors::save(&layouts).map_err(|e| fdo::Error::Failed(e.to_string()))?;
        }
        let yaml = outputs::render_display_yaml(&[with_hidden_panel(configs.clone())]);
        std::fs::write(outputs::config_dir().join(self.display_file), yaml)
            .map_err(|e| fdo::Error::Failed(e.to_string()))?;
        tracing::info!(
            method,
            outputs = configs.len(),
            "applied monitor configuration"
        );
        if let Some(chosen) = chosen_in(&configs) {
            *CHOSEN_PRIMARY.lock().unwrap_or_else(|e| e.into_inner()) = Some(chosen);
            changed();
        }
        Ok(())
    }

    #[zbus(signal)]
    async fn monitors_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property)]
    fn apply_monitors_config_allowed(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn night_light_supported(&self) -> bool {
        false // TODO(phase 4): gamma ramps through Mir
    }

    #[zbus(property)]
    fn panel_orientation_managed(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn power_save_mode(&self) -> i32 {
        0
    }
}

/// The monitor layout file umoja-mir runs with (main.rs).
static DISPLAY_FILE: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// mutter's switch-monitor modes (Super+P), as gnome-shell's
/// SwitchMonitorPopup offers them.
pub const SWITCH_MIRROR: u32 = 0;
pub const SWITCH_JOIN: u32 = 1;
pub const SWITCH_EXTERNAL: u32 = 2;
pub const SWITCH_BUILTIN: u32 = 3;

/// A laptop's own panel.
pub(crate) fn is_builtin(connector: &str) -> bool {
    ["eDP", "LVDS", "DSI"].iter().any(|p| connector.starts_with(p))
}

/// Connected monitors (on or off), by Mir's names.
fn connected_connectors() -> Vec<String> {
    let mut out: Vec<String> = kernel_connectors()
        .into_iter()
        .filter(|c| c.status == "connected")
        .map(|c| c.mir)
        .collect();
    out.sort();
    out.dedup();
    // The built-in panel first, as mutter lays them out.
    out.sort_by_key(|c| !is_builtin(c));
    out
}

/// Configs for one of the switch-monitor modes, or None when it can't apply
/// (one monitor, no built-in panel...). `current` holds what the enabled
/// outputs show now, by connector: (width, height, rate, scale).
fn switch_configs(
    mode: u32,
    connectors: &[String],
    current: &HashMap<String, (u32, u32, f64, f64)>,
    modes: &dyn Fn(&str) -> Vec<(u32, u32)>,
) -> Option<Vec<MonitorConfig>> {
    if connectors.len() < 2 {
        return None;
    }
    let builtin: Vec<&String> = connectors.iter().filter(|c| is_builtin(c)).collect();
    let external: Vec<&String> = connectors.iter().filter(|c| !is_builtin(c)).collect();
    let on: Vec<&String> = match mode {
        SWITCH_BUILTIN if !builtin.is_empty() => builtin.clone(),
        SWITCH_EXTERNAL if !external.is_empty() => external.clone(),
        SWITCH_MIRROR | SWITCH_JOIN => connectors.iter().collect(),
        _ => return None,
    };
    // A monitor's mode: what it shows now, else the kernel's preferred one.
    let mode_of = |c: &str| -> Option<(u32, u32, f64, f64)> {
        if let Some(m) = current.get(c) {
            return Some(*m);
        }
        modes(c).first().map(|(w, h)| (*w, *h, 60.0, 1.0))
    };
    let mut out = Vec::new();
    if mode == SWITCH_MIRROR {
        // The largest size every monitor can show.
        let lists: Vec<Vec<(u32, u32)>> = on.iter().map(|c| modes(c)).collect();
        let common = lists.first()?.iter().copied().filter(|m| lists.iter().all(|l| l.contains(m))).max_by_key(|(w, h)| w * h)?;
        for (i, c) in on.iter().enumerate() {
            let rate = current.get(c.as_str()).map(|m| m.2).unwrap_or(60.0);
            out.push(MonitorConfig {
                connector: c.to_string(),
                x: 0,
                y: 0,
                scale: 1.0,
                width: common.0,
                height: common.1,
                rate,
                rotation: "normal",
                primary: i == 0,
                enabled: true,
            });
        }
    } else {
        let mut x = 0;
        for (i, c) in on.iter().enumerate() {
            let (w, h, rate, scale) = mode_of(c)?;
            out.push(MonitorConfig {
                connector: c.to_string(),
                x,
                y: 0,
                scale,
                width: w,
                height: h,
                rate,
                rotation: "normal",
                primary: i == 0,
                enabled: true,
            });
            x += (w as f64 / scale).round() as i32;
        }
    }
    for c in connectors {
        if !on.contains(&c) {
            out.push(MonitorConfig {
                connector: c.clone(),
                enabled: false,
                ..Default::default()
            });
        }
    }
    Some(out)
}

/// Super+P: apply one of the display modes and keep it (monitors.xml too,
/// as gnome-shell's switcher does). False when it doesn't apply.
pub fn switch_config(mode: u32) -> bool {
    let Some(file) = DISPLAY_FILE.get() else { return false };
    let connectors = connected_connectors();
    let current: HashMap<String, (u32, u32, f64, f64)> = OUTPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .map(|o| {
            let (w, h) = o.pixel_size();
            (o.name.clone(), (w, h, o.refresh, o.scale))
        })
        .collect();
    let Some(configs) = switch_configs(mode, &connectors, &current, &kernel_modes) else {
        return false;
    };
    if let Err(e) = gnome_monitors::save(std::slice::from_ref(&configs)) {
        tracing::warn!(error = %e, "switch monitors: could not update monitors.xml");
    }
    let yaml = outputs::render_display_yaml(std::slice::from_ref(&configs));
    if let Err(e) = std::fs::write(outputs::config_dir().join(file), yaml) {
        tracing::warn!(error = %e, "switch monitors: could not write the layout");
        return false;
    }
    tracing::info!(mode, "switched display mode");
    true
}

/// Serve DisplayConfig on the session bus and emit MonitorsChanged.
pub fn start(display_file: &'static str) {
    let _ = DISPLAY_FILE.set(display_file);
    crate::session::RUNTIME.spawn(async move {
        let conn = match zbus::connection::Builder::session()
            .and_then(|b| b.name(BUS_NAME))
            .and_then(|b| b.serve_at(OBJECT_PATH, DisplayConfig { display_file }))
        {
            Ok(b) => match b.build().await {
                Ok(c) => c,
                Err(e) => return tracing::warn!(error = %e, "DisplayConfig unavailable"),
            },
            Err(e) => return tracing::warn!(error = %e, "DisplayConfig unavailable"),
        };
        crate::session::keep_name(conn.clone(), BUS_NAME);
        loop {
            CHANGED.notified().await;
            // Coalesce bursts (hotplug sends several updates).
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            // Mir reloads the file; let the monitors move before going by
            // where they are.
            const RELOAD: std::time::Duration = std::time::Duration::from_millis(400);
            if follow_moved_monitors(display_file) {
                tokio::time::sleep(RELOAD).await;
            }
            if ensure_new_outputs_placed(display_file) {
                tokio::time::sleep(RELOAD).await;
            }
            sync_lid(display_file);
            if let Ok(emitter) = SignalEmitter::new(&conn, OBJECT_PATH) {
                let _ = DisplayConfig::monitors_changed(&emitter).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greeter_puts_screens_side_by_side() {
        let out = |name: &str, x: i32, w: i32, h: i32| OutputState {
            name: name.into(),
            rect: Rect::new(x, 0, w, h),
            scale: 1.0,
            refresh: 60.0,
            width_mm: 0,
            height_mm: 0,
            orientation: 0,
        };
        // Mir's default: both at 0,0 (cloned).
        let mut map = BTreeMap::new();
        map.insert(1, out("DisplayPort-1-1", 0, 3440, 1440));
        map.insert(2, out("eDP-1", 0, 1920, 1200));
        let l = greeter_layout(&map).unwrap();
        assert_eq!((l[0].connector.as_str(), l[0].x), ("eDP-1", 0));
        assert_eq!((l[1].connector.as_str(), l[1].x), ("DisplayPort-1-1", 1920));
        assert_eq!((l[1].width, l[1].height), (3440, 1440));
        // Already arranged: nothing to write.
        map.insert(1, out("DisplayPort-1-1", 1920, 3440, 1440));
        assert!(greeter_layout(&map).is_none());
        // One screen: nothing to do.
        map.remove(&1);
        assert!(greeter_layout(&map).is_none());
    }

    #[test]
    fn primary_follows_choice_then_monitors_xml_then_builtin() {
        let out = |name: &str, x: i32| OutputState {
            name: name.into(),
            rect: Rect::new(x, 0, 1920, 1080),
            scale: 1.0,
            refresh: 60.0,
            width_mm: 0,
            height_mm: 0,
            orientation: 0,
        };
        let mut map = BTreeMap::new();
        map.insert(1, out("HDMI-A-1", 0));
        map.insert(2, out("eDP-1", 1920));
        let none = |_: &[String]| None;
        // No config: the laptop panel, even though HDMI is at the origin.
        assert_eq!(primary_id(&map, None, none), Some(2));
        // monitors.xml says HDMI.
        assert_eq!(
            primary_id(&map, None, |_: &[String]| Some("HDMI-A-1".into())),
            Some(1)
        );
        // A Settings choice for this exact set wins over monitors.xml...
        let chosen = (vec!["HDMI-A-1".into(), "eDP-1".into()], "eDP-1".to_string());
        assert_eq!(
            primary_id(&map, Some(&chosen), |_: &[String]| Some("HDMI-A-1".into())),
            Some(2)
        );
        // ...but not once the set of monitors changed.
        let stale = (vec!["DP-1".into(), "eDP-1".into()], "DP-1".to_string());
        assert_eq!(primary_id(&map, Some(&stale), none), Some(2));
        // No built-in panel: the one at the origin.
        map.remove(&2);
        map.insert(3, out("DP-1", 1920));
        assert_eq!(primary_id(&map, None, none), Some(1));
        assert_eq!(primary_id(&BTreeMap::new(), None, none), None);
    }

    #[test]
    fn layout_follows_monitors_to_other_connectors() {
        let m = |l: &[(&str, &str)]| -> Monitors {
            l.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
        };
        let saved = m(&[("DisplayPort-8", "X"), ("DisplayPort-9", "Y"), ("eDP-1", "P")]);
        assert!(moved_monitors(&saved, &saved).is_empty());
        // One gone, nothing moved.
        assert!(moved_monitors(&saved, &m(&[("eDP-1", "P")])).is_empty());
        // The dock's monitors got new numbers.
        let new = m(&[("DisplayPort-10", "X"), ("DisplayPort-11", "Y"), ("eDP-1", "P")]);
        let moved = moved_monitors(&saved, &new);
        assert_eq!(moved["DisplayPort-8"], "DisplayPort-10");
        assert_eq!(moved["DisplayPort-9"], "DisplayPort-11");
        // They swapped.
        let swapped = m(&[("DisplayPort-8", "Y"), ("DisplayPort-9", "X")]);
        let moved = moved_monitors(&saved, &swapped);
        assert_eq!(moved, m(&[("DisplayPort-8", "DisplayPort-9"), ("DisplayPort-9", "DisplayPort-8")]));
        // X where Y was, and Y not there yet: their names never collide.
        let moved = moved_monitors(&saved, &m(&[("DisplayPort-9", "X")]));
        assert_eq!(moved, m(&[("DisplayPort-8", "DisplayPort-9"), ("DisplayPort-9", "DisplayPort-8")]));
        // Another monitor in its place is not a move.
        assert!(moved_monitors(&saved, &m(&[("DisplayPort-8", "Z")])).is_empty());

        let yaml = "layouts:\n  default:\n    cards:\n    - card-id: 0\n      DisplayPort-8:\n        state: enabled\n      DisplayPort-9:\n        state: disabled\n";
        let out = rename_in_display(yaml, &moved);
        assert_eq!(
            default_layout_outputs(&out).unwrap(),
            [("DisplayPort-9".to_string(), true), ("DisplayPort-8".to_string(), false)]
        );
    }

    #[test]
    fn closed_lid_leaves_the_other_monitors() {
        let out = |name: &str, x: i32, y: i32, w: i32, h: i32| OutputState {
            name: name.into(),
            rect: Rect::new(x, y, w, h),
            scale: 1.0,
            refresh: 60.0,
            width_mm: 0,
            height_mm: 0,
            orientation: 0,
        };
        let mut map = BTreeMap::new();
        map.insert(1, out("eDP-1", 0, 0, 2880, 1800));
        assert!(lid_closed_layout(&map, 1).is_none()); // the only one
        map.insert(2, out("DisplayPort-9", 2880, 100, 2560, 1440));
        map.insert(3, out("DisplayPort-8", 5440, 100, 2560, 1440));
        let place = |c: &MonitorConfig| (c.connector.clone(), c.x, c.y, c.primary);
        let (on, panels) = lid_closed_layout(&map, 3).unwrap();
        assert_eq!(place(&on[0]), ("DisplayPort-9".into(), 0, 0, false));
        assert_eq!(place(&on[1]), ("DisplayPort-8".into(), 2560, 0, true));
        assert_eq!(panels.len(), 1);
        // The panel was primary: the leftmost of the others is.
        let (on, panels) = lid_closed_layout(&map, 1).unwrap();
        assert!(on[0].primary && !on[1].primary);
        // Kept from Settings with the lid closed: the panel to the right.
        let kept = with_panel_on(on, &panels);
        assert_eq!(place(&kept[2]), ("eDP-1".into(), 5120, 0, false));
        assert_eq!(chosen_in(&kept).unwrap().1, "DisplayPort-9");
        // Already off.
        map.remove(&1);
        assert!(lid_closed_layout(&map, 2).is_none());
    }

    #[test]
    fn layout_with_the_panel_off_is_kept() {
        let monitor = |name: &str, enabled| MonitorConfig {
            connector: name.into(),
            enabled,
            width: 2560,
            height: 1440,
            rate: 120.0,
            scale: 1.0,
            rotation: "normal",
            ..Default::default()
        };
        let on = [monitor("DisplayPort-10", true), monitor("DisplayPort-11", true)];
        let panel = [monitor("eDP-1", true)];
        let yaml = |configs: &[MonitorConfig]| outputs::render_display_yaml(&[configs.to_vec()]);
        let off = yaml(&[on[0].clone(), on[1].clone(), monitor("eDP-1", false)]);
        assert!(layout_has_panels_off(&off, &on, &panel));
        // The panel is on, or not mentioned.
        assert!(!layout_has_panels_off(&yaml(&[on[0].clone(), on[1].clone(), panel[0].clone()]), &on, &panel));
        assert!(!layout_has_panels_off(&yaml(&on), &on, &panel));
        // A monitor has no place yet.
        assert!(!layout_has_panels_off(&yaml(&[on[0].clone(), monitor("eDP-1", false)]), &on, &panel));
    }

    #[test]
    fn refresh_rate_changes_alone() {
        let monitor = |name: &str| OutputState {
            name: name.into(),
            rect: Rect { x: 0, y: 0, w: 2560, h: 1440 },
            scale: 1.0,
            refresh: 59.95,
            width_mm: 600,
            height_mm: 330,
            orientation: 0,
        };
        let mut map = BTreeMap::from([(1, monitor("DisplayPort-8")), (2, monitor("DisplayPort-9"))]);
        assert!(set_refresh(&mut map, "DisplayPort-8", 119.99));
        assert_eq!(map[&1].refresh, 119.99);
        assert_eq!(map[&2].refresh, 59.95);
        assert!(!set_refresh(&mut map, "DisplayPort-8", 119.99));
        assert!(!set_refresh(&mut map, "DisplayPort-10", 119.99));
        // What the next change in Settings writes for a monitor left alone.
        assert_eq!(current_config(&map[&1], false).rate, 119.99);
    }

    #[test]
    fn new_monitor_goes_to_the_right() {
        let yaml = outputs::render_display_yaml(&[vec![MonitorConfig {
            connector: "eDP-1".into(),
            scale: 1.0,
            width: 1920,
            height: 1200,
            rate: 60.0,
            rotation: "normal",
            enabled: true,
            ..Default::default()
        }]]);
        let listed = default_layout_outputs(&yaml).unwrap();
        assert_eq!(listed, vec![("eDP-1".to_string(), true)]);
        let out = |name: &str, w: i32, h: i32| OutputState {
            name: name.into(),
            rect: Rect::new(0, 0, w, h),
            scale: 1.0,
            refresh: 60.0,
            width_mm: 0,
            height_mm: 0,
            orientation: 0,
        };
        let mut map = BTreeMap::new();
        map.insert(1, out("eDP-1", 1920, 1200));
        assert_eq!(place_new_outputs(&map, &listed), None);
        map.insert(2, out("DP-5", 2560, 1440));
        let cfg = place_new_outputs(&map, &listed).unwrap();
        let dp = cfg.iter().find(|c| c.connector == "DP-5").unwrap();
        assert_eq!((dp.x, dp.y, dp.width, dp.height), (1920, 0, 2560, 1440));
        let edp = cfg.iter().find(|c| c.connector == "eDP-1").unwrap();
        assert_eq!((edp.x, edp.y), (0, 0));
        // Written back, both are known: nothing more to do.
        let again = outputs::render_display_yaml(&[cfg]);
        let listed = default_layout_outputs(&again).unwrap();
        assert_eq!(place_new_outputs(&map, &listed), None);

        // A monitor switched off in Settings stays off and isn't "new".
        let off = outputs::render_display_yaml(&[vec![
            MonitorConfig {
                connector: "eDP-1".into(),
                scale: 1.0,
                rotation: "normal",
                enabled: true,
                ..Default::default()
            },
            MonitorConfig {
                connector: "DP-5".into(),
                enabled: false,
                ..Default::default()
            },
        ]]);
        let listed = default_layout_outputs(&off).unwrap();
        assert_eq!(
            listed,
            vec![("eDP-1".to_string(), true), ("DP-5".to_string(), false)]
        );
        map.remove(&2);
        assert_eq!(place_new_outputs(&map, &listed), None);
        map.insert(3, out("HDMI-A-1", 1920, 1080));
        let cfg = place_new_outputs(&map, &listed).unwrap();
        assert!(cfg.iter().any(|c| c.connector == "DP-5" && !c.enabled));
        let hdmi = cfg.iter().find(|c| c.connector == "HDMI-A-1").unwrap();
        assert_eq!(hdmi.x, 1920);
    }

    #[test]
    fn switch_modes() {
        let connectors = vec!["eDP-1".to_string(), "DP-1".to_string()];
        let mut current = HashMap::new();
        current.insert("eDP-1".to_string(), (2880u32, 1800u32, 60.0, 2.0));
        current.insert("DP-1".to_string(), (1920u32, 1080u32, 60.0, 1.0));
        let modes = |c: &str| -> Vec<(u32, u32)> {
            if c == "eDP-1" { vec![(2880, 1800), (1920, 1080), (1280, 720)] } else { vec![(1920, 1080), (1280, 720)] }
        };
        let join = switch_configs(SWITCH_JOIN, &connectors, &current, &modes).unwrap();
        assert_eq!(join[1].x, 1440);
        assert!(join.iter().all(|c| c.enabled));
        let mirror = switch_configs(SWITCH_MIRROR, &connectors, &current, &modes).unwrap();
        assert!(mirror.iter().all(|c| c.x == 0 && c.width == 1920));
        let ext = switch_configs(SWITCH_EXTERNAL, &connectors, &current, &modes).unwrap();
        assert!(ext.iter().any(|c| c.connector == "eDP-1" && !c.enabled));
        assert!(ext.iter().any(|c| c.connector == "DP-1" && c.enabled && c.primary));
        assert!(switch_configs(SWITCH_JOIN, &connectors[..1], &current, &modes).is_none());
    }

    #[test]
    fn finds_monitors_by_what_mir_read() {
        let known = parse_monitors(
            "DisplayPort-10\tMaker/Monitor 27/2874/SN1/1001\nDisplayPort-11\tMaker/Monitor 27/2874/SN2/1002\n",
        );
        let id = |serial_number| hidpi::MonitorIdentity {
            vendor: "ACR".into(),
            product: "Monitor 27".into(),
            serial: "SN".into(),
            product_code: 2874,
            serial_number,
        };
        assert_eq!(mir_name_for(&known, &id(1002)).as_deref(), Some("DisplayPort-11"));
        assert_eq!(mir_name_for(&known, &id(1)), None);
        let twins = parse_monitors("DisplayPort-1\ta/b/2874//0\nDisplayPort-2\ta/b/2874//0\n");
        assert_eq!(mir_name_for(&twins, &id(0)), None);
        // Mir's rates have two decimals.
        let modes = [(2560, 1440, 59.951), (2560, 1440, 143.9912), (2560, 1440, 144.0004), (1920, 1080, 143.99)];
        let at = |rate| MonitorConfig { width: 2560, height: 1440, rate, ..Default::default() };
        assert_eq!(nearest_rate(&modes, &at(143.99)), 143.9912);
        assert_eq!(nearest_rate(&modes, &at(144.0)), 144.0004);
        assert_eq!(nearest_rate(&modes, &at(75.0)), 75.0);
    }

    #[test]
    fn mir_counts_ports_of_each_type() {
        let card = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        // A dock's monitors on a laptop with two ports of its own.
        let names = mir_connector_names(&[
            card(&["eDP-1", "HDMI-A-1", "DP-1", "DP-2", "Writeback-1", "DP-10", "DP-11"]),
            card(&["DP-3", "HDMI-A-2"]),
        ]);
        assert_eq!(
            names[0],
            ["eDP-1", "HDMI-A-1", "DisplayPort-1", "DisplayPort-2", "Writeback-1", "DisplayPort-3", "DisplayPort-4"]
        );
        assert_eq!(names[1], ["DisplayPort-1-1", "HDMI-A-1-1"]);
    }

    #[test]
    fn finds_the_connected_port() {
        let c = |name: &str, mir: &str, status: &str| KernelConnector {
            path: Default::default(),
            card: "card1".into(),
            name: name.into(),
            mir: mir.into(),
            id: None,
            status: status.into(),
        };
        let all = [
            c("DP-8", "DisplayPort-7", "disconnected"),
            c("DP-10", "DisplayPort-8", "connected"),
            c("DP-3", "DisplayPort-1-1", "connected"),
        ];
        let name = |mir: &str| find_connector(&all, mir).map(|c| c.name.as_str());
        assert_eq!(name("DisplayPort-8"), Some("DP-10"));
        assert_eq!(name("DisplayPort-1-1"), Some("DP-3"));
        // Mir skipped the first card: the kernel's number still finds it.
        assert_eq!(name("DisplayPort-3"), Some("DP-3"));
        assert_eq!(name("DisplayPort-7"), None);
    }

    /// Run by hand on a real machine: prints what the kernel offers.
    #[test]
    #[ignore]
    fn live_kernel_modes() {
        for c in kernel_connectors() {
            println!("{}-{} = {} ({})", c.card, c.name, c.mir, c.status);
            if c.status != "disconnected" {
                println!("  {:?}", kernel_mode_rates(&c.mir));
            }
        }
        for p in ports() {
            println!("{p:?}");
        }
    }

    #[test]
    fn mode_ids_round_trip() {
        assert_eq!(mode_id(2880, 1800, 120.0), "2880x1800@120.000");
        assert_eq!(
            parse_mode_id("2880x1800@120.000"),
            Some((2880, 1800, 120.0))
        );
        assert_eq!(parse_mode_id("junk"), None);
    }

    #[test]
    fn apply_request_validation() {
        // Settings sends back the 166⅔% it was offered, as a float.
        let ok = vec![(
            0,
            0,
            1.666_666_7,
            0u32,
            true,
            vec![(
                "eDP-1".to_string(),
                "2880x1800@120.000".to_string(),
                Props::new(),
            )],
        )];
        let cfg = configs_from_request(&ok).unwrap();
        assert!((cfg[0].scale - 1.666_666_7).abs() < 1e-6);
        assert_eq!(cfg[0].width, 2880);

        let bad_scale = vec![(
            0,
            0,
            3.0,
            0u32,
            true,
            vec![(
                "HDMI-1".to_string(),
                "1920x1080@60.000".to_string(),
                Props::new(),
            )],
        )];
        assert!(configs_from_request(&bad_scale).is_err());

        let rotated = vec![(
            0,
            0,
            1.0,
            1u32,
            true,
            vec![(
                "HDMI-1".to_string(),
                "1920x1080@60.000".to_string(),
                Props::new(),
            )],
        )];
        let cfg = configs_from_request(&rotated).unwrap();
        assert_eq!(cfg[0].connector, "HDMI-A-1");
        assert_eq!(cfg[0].rotation, "left");
    }

    #[test]
    fn pixel_size_accounts_for_scale_and_rotation() {
        let o = OutputState {
            name: "eDP-1".into(),
            rect: Rect::new(0, 0, 1646, 1029),
            scale: 1.75,
            refresh: 120.0,
            width_mm: 302,
            height_mm: 189,
            orientation: 0,
        };
        assert_eq!(o.pixel_size(), (2881, 1801));
        let r = OutputState {
            orientation: 90,
            rect: Rect::new(0, 0, 1080, 1920),
            scale: 1.0,
            ..o
        };
        assert_eq!(r.pixel_size(), (1920, 1080));
    }
}
