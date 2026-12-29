# Patched Mir for ppa:ken-vandine/umoja

We carry small patches on top of the archive's Mir and publish it to the
Umoja PPA:

- `patches/3001_touchpad-gesture-hook.patch`: the evdev input platform looks
  up `mir_touchpad_gesture_hook` in the server executable (`dlsym`) and calls
  it for each swipe, pinch and hold event. No Mir ABI changes; a server
  without the hook behaves as before. umoja-mir defines and exports it
  (`crates/umoja-mir/src/ffi.rs`, `build.rs`).
- `patches/3002_xwayland-primary-selection.patch`: Mir's Xwayland support
  only syncs CLIPBOARD, so middle-click paste didn't cross between X11 and
  Wayland apps. The patch runs a second clipboard source/provider pair for
  PRIMARY against the server's primary selection clipboard (the one behind
  `zwp_primary_selection_device_manager_v1`). Internal only, no ABI change.
- `patches/3003_popup-reposition-aux-rect-offset.patch`: `xdg_popup.reposition`
  dropped the parent layer surface's margin offset (the create path keeps
  it), so a repositioned popup, such as a GTK tooltip, landed margin pixels
  too high. The quick-reply Send tooltip covered the button and ate clicks.
- `patches/3004_background-blur.patch`: implements `ext-background-effect-v1`.
  A client sets a blur region on its surface and the GL renderer blurs what
  is behind it before drawing the surface: it grabs the region's bounding
  box from the frame, runs dual-Kawase down/up passes at reduced resolution
  and draws the result back weighted by the surface's own alpha, so rounded
  corners and shadows stay crisp. `MIR_BLUR_PASSES` (1-6, default 3) and
  `MIR_BLUR_OFFSET` (default 2.0) in umoja-mir's environment tune the
  strength. The frontend hands regions to the renderer through
  `mir::graphics::background_blur` (exported from libmirplatform in its own
  `MIR_PLATFORM_2.28_umoja` version node); `mrg::Renderer` only gains a
  private class and method, so its ABI is unchanged. umoja-panel and
  umoja-dock request it (`umoja_common::blur`).
- `patches/3005_surface-destroy-pending-syncobj-commit.patch`: a commit
  with a linux-drm-syncobj acquire point waits on an fd source in the
  Wayland event loop, but `~WlSurface()` never removed it. When the client
  died first (umoja-panel killed for a protocol error while the screen was
  off, 2026-11-09), the fence later ran `complete_commit()` on the freed
  surface, which spun forever in `std::advance` over a garbage list; the
  main loop then blocked in `WaylandConnector::stop()` at the next VT
  switch. Upstream report draft: `upstream-bugs/syncobj-commit-after-surface-destroy.md`.
- `patches/3006_logind-own-session.patch`: Mir took control of seat0's
  *active* logind session. umoja-session restarts a crashed umoja-mir in the
  same login, and if the user was on another VT then, Mir controlled that
  session and never resumed after switching back. It now uses
  `XDG_SESSION_ID` (falling back to the active session). Upstream report
  draft: `upstream-bugs/logind-active-session-not-own.md`.
- `patches/3009_cross-gpu-cpu-copy.patch`: GL/Vulkan windows still showed
  stripes of wrong content on NVIDIA-driven monitors (wl_shm windows were
  fine). A client dma-buf drawn on a GPU other than the one that imported it
  is now read back once per commit through the importing GPU and uploaded
  like a wl_shm buffer (`MIR_CROSS_GPU_CPU_COPY=0` turns this off).
  The copy buffers are pooled (umoja14): a window redrawing on that
  monitor used to zero and fault in a fresh multi-megabyte buffer and a new
  texture every frame. While `$XDG_RUNTIME_DIR/umoja-debug-windows` exists,
  Mir logs the amount copied every 10 s with the most-copied buffer sizes.
- `patches/3021_drm-connector-no-reprobe.patch` (umoja24): Mir asked the
  kernel to probe every connector again at each query, four times over at
  startup; two empty DisplayPort ports cost 0.68 s per probe on p16g3 (5.5 s
  of black screen at every login). On i915/xe a connector the kernel already
  reports as disconnected is no longer probed; connected ones and other
  drivers still are (umoja26: nvidia-drm needs the probe to notice an
  unplug). `MIR_DRM_ALWAYS_PROBE=1` turns it off.
- `patches/3022_unconsumed-frame-callbacks.patch` (umoja27): Mir answers
  `wl_surface.frame` only when a compositor uses the committed buffer, and
  skips the buffers of fully covered surfaces. The live session's installer
  starts under the full-screen welcome screen; its frame callback waited,
  GTK stopped drawing, and uncovering it didn't bring a composite that used
  the buffer, so Install Umoja seemed dead (clicks worked, the screen never
  changed) until a VT switch redrew everything. Callbacks still waiting
  0.5–1 s after their commit are now answered anyway, so a covered client
  redraws at about 1 Hz instead of stalling; a visible one never waits that
  long.
- `patches/3023_seat-num-lock.patch` (umoja28): Mir keeps lock state per
  keyboard, starts each with Num Lock off and has no way for the shell to
  set it, so GNOME's remembered Num Lock (`remember-numlock-state`,
  `numlock-state`) could not be restored. If the server exports
  `mir_num_lock_initial_hook` (umoja-mir's `src/numlock.rs`, found with
  `dlsym`), the key mapper asks it once whether Num Lock starts on and then
  keeps one Num Lock for the seat like mutter: every keyboard, including
  ones plugged in later, follows it, toggling it on one toggles it and the
  LED on all, and `mir_num_lock_changed_hook` hears each change so
  umoja-mir can save it. No hooks, no change; no ABI change.
- `patches/3024_mru-skip-minimized.patch` (umoja29): Mir's focus fallback
  (closing or minimizing the active window) picked from every window not
  hidden, so a minimized one, even one from another workspace, came back on
  its own. `MRUWindowList::visible()` now skips minimized windows too, as
  mutter's focus_default_window does. Explicit activation (dock, Alt+Tab)
  still restores them.
- `patches/3025_xdg-window-menu-and-ping.patch` (umoja29): Mir 2.28 leaves
  `xdg_toplevel.show_window_menu` and `xdg_wm_base.pong` as TODO stubs.
  The first now calls `mir_show_window_menu_hook(surface, x, y)` (right-click
  on a GTK header bar opens umoja-mir's window menu), and xdg-shell hands
  `mir_xdg_ping_setup_hook` a function that pings every `xdg_wm_base` of a
  process, with each pong going to `mir_xdg_pong_hook` (GNOME's "App is not
  responding" dialog). Hooks found with `dlsym`; none, no change.
- `patches/3026_activation-hooks.patch` (umoja29): before raising a window
  for a valid xdg-activation token or a foreign-toplevel `activate` (the
  dock), Mir calls `mir_user_activation_hook(surface)`, and for a refused
  token `mir_activation_refused_hook(surface)`. umoja-mir uses them to tell
  the user's activations (which may switch workspace) from an app raising
  itself (which only asks for attention, GNOME's "is ready").
- `patches/3027_surface-linger-hook.patch` (umoja29): a closing window's
  surface left the scene as soon as the client destroyed it, so it couldn't
  fade out. When removing a surface the stack now asks
  `mir_surface_linger_hook(surface)`; while it answers non-zero the surface
  is still drawn on top of its old layer (no input), and fading or scaling
  it redraws the scene. umoja-mir answers for the 150 ms of its close
  animation (`crates/umoja-mir/src/shim/surface_effects.cpp`).
- `patches/3020_cross-gpu-map-linear.patch`: the 3009 copy cost 5.5 ms of
  `glReadPixels` per 6 MB buffer on the compositing thread (measured on
  p16g3: 450 MB/s, 4 s of every 10 s, with two windows redrawing on the
  NVIDIA monitor). A linear dma-buf is now mapped and copied with memcpy
  instead. `MIR_DMABUF_LINEAR_ONLY=1` makes Mir offer clients only the
  linear modifier so their buffers qualify; umoja-mir sets it when a
  monitor is on the other GPU (`crates/umoja-mir/src/gpu.rs`). Spare copy
  buffers are released when a new size is needed, and the debug line says
  how many copies were mapped.
- `patches/3010_xwayland-initial-net-wm-state.patch`: `XWaylandSurface::map()`
  queued a read of `_NET_WM_STATE` but never called the returned cookie, so
  an X11 window's initial state was ignored. Wine/Proton games map their
  window already fullscreen, and showed as a tiny restored window at the
  bottom of the screen until they asked again.
- `patches/3011_direct-scanout-switch.patch`: `MIR_DIRECT_SCANOUT=0` makes
  the compositor always composite instead of handing a fullscreen client's
  buffer straight to the display. umoja-mir sets it on hybrid laptops with
  a screen on the discrete GPU: a fullscreen game there (buffer drawn on
  the other GPU) showed a white screen and stalled until Alt+Tab.
- `patches/3012_cursor-surface-offset-and-hidden-role.patch`: cursors that
  clients draw themselves. GTK switches cursor images with `wl_surface.offset`
  instead of a new `set_cursor`; Mir ignored it, so the terminal's I-beam was
  drawn at the arrow's hotspot and selections didn't line up. The hotspot is
  now also converted to buffer pixels on scaled outputs. And hiding the
  pointer (VTE does on typing and paste) dropped the cursor surface's role,
  so the pointer stayed invisible until it left the window.
- `patches/3013_confine-pointer-fractional-edge.patch`: the pointer was
  confined to the screens after rounding its position towards zero, so a
  position between -1 and 0 (pushed past the top or left edge) was never
  clamped and clients got events at a negative surface position. A click
  with the pointer pushed into the top bar's corners missed the system menu
  and Activities.
- `patches/3014_screencopy-region-output-local.patch`: `wlr-screencopy`'s
  `capture_output_region` region is output-local (wf-recorder subtracts the
  output's position), but Mir clipped it against the output in layout
  coordinates, so recording a region on a monitor right of another came out
  cropped to the left part of that monitor.
- `patches/3015_screencopy-renderer-per-size.patch`: the screen shooter
  kept one GL renderer, for the last capture's size, so grim capturing two
  monitors of different sizes built two new renderers (shaders, blur
  targets) for every screenshot. The overview's background preview refresh
  did that every 10 seconds. It now keeps one renderer per size (up to 4).
- `patches/3016_xdg-activation-no-focus-stealing-prevention.patch`: Mir's
  xdg-activation behaved like GNOME's focus stealing prevention and left the
  window a click asked for behind. Only the focused client got a real token,
  so the top bar (a layer surface) got a bogus one when a notification was
  clicked; any key press or focus change revoked pending tokens; tokens
  expired after 3 s. A client naming the serial of an input event it
  received now gets a real token, key presses and focus changes don't revoke
  tokens, and they last 30 s (still single use).
- `patches/3017_window-for-xdg-toplevel.patch`: `miral::window_for()`
  accepted wl_surface, xdg_surface and layer surfaces but not xdg_toplevel.
  umoja-mir's xdg-session-management-v1 (`src/shim/session_management.cpp`)
  gets xdg_toplevels from `add_toplevel`/`restore_toplevel` and needs their
  window. Without the patch it falls back to matching a client's next
  window.
- `patches/3018_scene-filter-hook.patch`: Mir can only capture an area of
  the screen with everything on it. The surface stack now asks
  `mir_scene_filter_hook` (exported by umoja-mir, found with `dlsym`) about
  each surface when building a compositor's scene: 1 shows it even when
  hidden, 0 leaves it out, -1 keeps the usual rules. umoja-mir answers only
  for its own screen shooter (`CaptureWindow` on org.umoja.Compositor), so
  it renders one window alone, minimized or on another workspace too, for
  the Alt+Tab, overview and dock thumbnails. No ABI change.
- `patches/3019_xwayland-override-redirect-no-wm-state.patch` (umoja19):
  Steam's menus showed as blank white boxes or closed again at once. An X11
  override-redirect window never gets a MapRequest, so Mir creates its
  surface in the hidden (withdrawn) state, and the XWM reported that back:
  it set `_NET_WM_STATE_HIDDEN` on the menu Steam had just mapped and
  lowered it to the bottom of the X stack, and Chromium hid the menu. The
  XWM now leaves WM_STATE, `_NET_WM_STATE` and hidden-state restacking off
  override-redirect windows, as ICCCM expects.
- `patches/3028_dimmer-late-idle.patch` (umoja30): Mir re-registers its
  idle observers whenever the display-off timeout changes (and at lock and
  unlock when the timeouts differ). A dimmer registered while already idle
  hears so through the idle hub's executor, so its `idle()` could land
  after `clear_observers()` had already undimmed and dropped it: the dim
  renderable stayed for good, the whole screen and every recording at half
  brightness until the compositor restarted (2026-11-22: dim, lock at the
  blank, fingerprint unlock, then a whole demo take recorded dim). Retired
  dimmers now undim and ignore a late `idle()`, and remove their renderable
  when destroyed.
- `patches/3029_fenced-commits-in-order.patch` (umoja31): a commit with a
  linux-drm-syncobj acquire point waits for its fence, and a commit arriving
  before that superseded it, releasing the waiting buffer unused. A game
  drawing faster than its GPU finishes (Vulkan MAILBOX while GPU bound:
  Potluck on the 8060S, 2026-11-27) always has its next frame committed by
  then, so every frame was dropped and the window froze while the game kept
  drawing (its menu only redrew when focus left it). Commits now queue in
  order, each with its own state from `commit()` (canonical/mir#5460's
  missing snapshot), and apply as their fences signal; a waiting frame is
  dropped only once a newer one is ready, its other state going with that
  one, and only 16 can queue. `WlSurfaceState::update_from()` now keeps the
  opaque region and surface specification when merging. Upstream report
  draft: `upstream-bugs/syncobj-commit-superseded-before-ready.md`.
- `patches/3030_high-priority-egl-context.patch` (umoja31): Mir's GL
  contexts had default priority, so a game keeping the GPU busy left every
  composite queued behind its frames and the whole desktop lagged. The
  gbm-kms and egl-generic rendering platforms and the cross-GPU copy surface
  now ask for high priority (`EGL_IMG_context_priority`, as mutter and KWin
  do), falling back to a normal context when the extension is missing or
  context creation fails. What EGL reports is logged once at start
  (`EGL context priority: ...`). The kernel decides in the end: amdgpu and
  i915 give high priority only to the DRM master or a process with
  `CAP_SYS_NICE`, and Mir renders on the render node, so without that
  capability umoja-mir may still run at normal priority (EGL reports high
  either way on Mesa 26.2/amdgpu).
- The blur patch's GL error drain is bounded (a lost context reports
  `GL_CONTEXT_LOST` forever).
- `UPSTREAM`: the archive source version we patch; our version adds
  `umoja<N>` (`SUFFIX`), which sorts above it and above `ubuntu<N>` updates.

`build-source.sh <workdir>` fetches that source from Launchpad, adds the
patches and the changelog entry, and leaves `mir-<ver>/` ready for
`dpkg-buildpackage`. `.github/workflows/mir.yml` test-builds the binaries
and uploads the source package to the PPA.

When the archive moves to a new Mir, bump `UPSTREAM` (and refresh the patch).
- `patches/3031_wl-output-enter-after-done.patch`: `wl_surface.enter` for a
  wl_output the client had just bound was sent before the output's
  geometry/modes/done (the window role listens before the new instance
  exists), which Qt reports as "Ignoring unexpected wl_surface.enter". Enters
  and leaves wait until the instance is ready (next idle point of the loop).
- `patches/3032_wake-unique-crtcs.patch` (umoja33, umoja34 with the unit test updated): waking the screens with
  an external monitor attached ended the session ("Page flip for crtc_id is
  already scheduled", p14s, five times 2026-12-04 to 12-07). DPMS off clears
  both CRTCs, and on wake each output picks one in `ensure_crtc()`, where a
  CRTC another output was just given but hasn't set a mode on still looks
  free to the kernel, so both outputs could get the same one
  (canonical/mir#3249). Outputs now record the CRTC each holds, per DRM
  device, and skip one another holds; `schedule_flip()` logs and falls back
  to setting the CRTC instead of throwing if two still meet.
- `patches/3033_xwayland-late-state-request.patch` (umoja35): X11 games (SDL,
  Unity) opened fullscreen or as a window with a title bar at random. They
  ask for fullscreen right after mapping, and a request that came while Mir
  was creating the window's surface was overwritten with the state from
  before it. Such a request is now kept and applied once the surface exists.
- `patches/3034_xwayland-emulated-resolutions.patch` (umoja35): a fullscreen
  X11 window gets the size of the resolution Xwayland emulates for it
  (`_XWAYLAND_RANDR_EMU_MONITOR_RECTS`), as in mutter. Resizing it to the real
  monitor made Xwayland stop scaling the picture and the pointer. Also keeps
  the X11 position right when the title bar goes, and handles property
  replies in order.
- `patches/3035_xwayland-primary-output.patch` (umoja35): makes the output
  named by `mir_primary_output_hook` (umoja-mir's `display_config.rs`) the
  X11 primary output. Without one, games took the first output, usually the
  laptop panel, and listed only its resolutions. X11 sees logical sizes, so a
  scaled monitor still offers those rather than the panel's own.
- `patches/3036_xwayland-fullscreen-monitor.patch` (umoja35): an X11 window
  goes fullscreen on the monitor the client moved it to, not the one it was
  first placed or maximized on. Needed with 3035: games now ask for the
  primary monitor.
- `patches/3037_kms-hotplug-while-drawing.patch` (umoja36): resuming on a
  dock ended the session ("Output eDP-1 has no associated CRTC to wait on").
  A hotplug refreshes each output's connector and CRTC on the main loop while
  its compositor thread may be waiting for a page flip. The wait now uses the
  CRTC the flip was scheduled on, a mutex guards the shared state, and an
  output whose CRTC, mode or connector went away is skipped instead of being
  fatal or a segfault.
- `patches/3038_keep-unchanged-outputs-on.patch` (umoja37): closing or opening
  a docked laptop's lid, or changing one monitor's mode, made every monitor go
  black for about a second. The gbm-kms display rebuilt all its sinks for any
  change, and dropping the framebuffer on screen makes the kernel turn that
  output off. Sinks whose outputs scan out the same as before are now kept.
- `patches/3039_layer-surface-without-output.patch` (umoja38): resuming on a
  dock left the session locked without a lock screen. While no output is on,
  a layer surface that ignores exclusive zones was given a size of 0x0, and a
  client that acked it was disconnected ("width must be positive"). Such a
  surface now picks its own size until there is an output.
