#!/bin/sh
# Fetch the archive's Mir source and apply Umoja's patches (see README.md).
# Usage: build-source.sh <workdir> [series]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
work=$1
series=${2:-stonking}
upstream=$(cat "$here/UPSTREAM")
suffix=$(cat "$here/SUFFIX")

mkdir -p "$work"
cd "$work"
dget -u "https://launchpad.net/ubuntu/+archive/primary/+sourcefiles/mir/$upstream/mir_$upstream.dsc"
src=$(find . -maxdepth 1 -type d -name 'mir-*' | head -n1)
cd "$src"
for p in "$here"/patches/*.patch; do
    cp "$p" debian/patches/
    basename "$p" >> debian/patches/series
done
# Check they apply now rather than in the middle of a build.
QUILT_PATCHES=debian/patches quilt push -a
QUILT_PATCHES=debian/patches quilt pop -a
dch --newversion "$upstream$suffix" --distribution "$series" --force-distribution \
    "Pass libinput touchpad gestures to the shell (mir_touchpad_gesture_hook), for Umoja's GNOME-style workspace swipes."
dch --append "Bridge the PRIMARY selection between Xwayland and Wayland apps, for middle-click paste."
dch --append "Keep a layer surface's margin when a popup is repositioned, so tooltips stop covering their widget."
dch --append "Blur the background behind surfaces that ask for it (ext-background-effect-v1), for Umoja's frosted panel, dock, menus and notifications."
dch --append "Drop a surface's pending explicit-sync commit when the surface is destroyed (use-after-free that hung the Wayland thread)."
dch --append "Take control of our own logind session (XDG_SESSION_ID), so a compositor restarted while another VT is active resumes when switched back."
dch --append "Honour wl_surface.offset and buffer scale for client cursor hotspots, and keep a hidden cursor surface's role, so GTK terminal cursors line up and come back after hiding."
dch --append "Confine the pointer when it is pushed just past the top or left screen edge, so clicks in the top bar's corners reach it."
dch --append "wlr-screencopy: read a capture_output_region region as output-local, as the protocol says, so recording part of a monitor not at the layout origin is not cropped."
dch --append "Reuse the cross-GPU CPU copy buffers instead of allocating one per frame, and log the copy volume in Umoja's window debug mode."
dch --append "Screencopy: keep a renderer per capture size, so capturing monitors of different sizes in turn does not rebuild the GL renderer every time."
dch --append "xdg-activation: give a token to a client the user is interacting with even without keyboard focus (the top bar), stop revoking tokens on key presses and focus changes, and let them live 30 s, so clicked notifications and links bring their window forward."
dch --append "Let miral::window_for() resolve an xdg_toplevel to its window, for Umoja's xdg-session-management (apps getting their windows back where they left them)."
dch --append "Let the server pick which surfaces its own screen shooter renders (mir_scene_filter_hook), for Umoja's live window thumbnails in Alt+Tab, the overview and the dock."
dch --append "Cross-GPU copy: map linear client buffers instead of reading them back through GL (MIR_DMABUF_LINEAR_ONLY=1 offers clients only linear buffers), and release spare copy buffers."
dch --append "Read connector state from the kernel without forcing a probe, so empty DisplayPort ports do not add seconds of black screen to every start."
dch --append "Answer frame callbacks whose buffer the compositor has not used after half a second, so a window that starts fully covered (the installer under the welcome screen) does not stop drawing until a VT switch."
dch --append "Keep one Num Lock for the whole seat when the server asks for it (mir_num_lock_initial_hook), so Umoja can restore and remember it across sessions like GNOME."
dch --append "Don't leave the screen dimmed for good when the idle timeouts change while it is idle (a late idle() reached a dimmer already dropped)."
dch --append "Explicit sync: keep commits waiting for their fences in order instead of dropping a frame that is not ready yet, so games presenting with Vulkan MAILBOX while GPU bound keep updating."
dch --append "Ask for high-priority EGL contexts for compositing where the driver allows it, so a game keeping the GPU busy does not hold up the desktop."
dch --append "Send wl_surface.enter for a newly bound wl_output only after its geometry, modes and done, so Qt apps stop logging unexpected wl_surface.enter."
dch --append "Never give two outputs the same CRTC when screens wake from DPMS off, and log instead of aborting if two meet on one, so waking a laptop with an external monitor no longer ends the session."
dch --append "Xwayland: apply a window state the client asks for while its window is still opening, so games that go fullscreen as they start no longer end up as a window at random."
dch --append "Xwayland: give a fullscreen window the resolution Xwayland emulates for it, so games at another resolution fill the screen and get the pointer where it is."
dch --append "Xwayland: set the X11 primary output from the shell's (mir_primary_output_hook), so games start on it and offer its resolutions."
dch --append "Xwayland: go fullscreen on the monitor the client moved its window to."
dch --append "Survive monitors and docks changing while a frame is being drawn (unplugging, or resuming from suspend on a dock), which could end the session."
dch --append "Leave the other monitors on when one changes or a laptop's lid closes, instead of setting every one up again (a second of black)."
dch --append "Don't disconnect a client that maps a layer or lock surface while every monitor is off (resuming on a dock lost the panel and lock screen)."
echo "$PWD"
