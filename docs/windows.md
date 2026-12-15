# Windows host (experimental, untested on real hardware)

The Windows backend has been type-checked against the Win32 bindings by
cross-compiling from Linux. **It has never been run on Windows.** Expect to
fix things on first contact.

## What you need

1. **A virtual display driver.** Windows cannot create a monitor from user
   code; an indirect display driver has to provide spare ones. Sidescreen
   does not ship a driver. Install a signed open-source one, for example
   "Virtual Display Driver" (MikeTheTech), and give it at least as many
   monitors as devices you want to connect at once (one per phone/tablet).
   Add the sizes your devices use to the driver's resolution list. If a size
   is missing, Sidescreen picks the closest mode and logs a warning; touch
   stays exact only when the size matches.
2. **GStreamer for Windows** (the MSVC or MinGW runtime installer, "complete"
   install) so that `d3d11screencapturesrc`, `x264enc`, `webrtcbin` and
   friends exist. `sidescreen` checks for them at start.
3. Build with `cargo build --release` on Windows (needs the GStreamer
   development files and `PKG_CONFIG_PATH` set).

## How it works

* Claim: Sidescreen finds an unused virtual display (matching a list of known
  driver names; extend with `SIDESCREEN_VIRTUAL_DISPLAY_MATCH=name1,name2`),
  sets its mode and places it right of the existing desktop.
* Capture: `d3d11screencapturesrc` on that monitor's handle, then the same
  x264 / WebRTC path as Linux.
* Input: fingers use `InjectTouchInput` (real multi-touch); mouse and pen use
  `SendInput`. If touch injection is unavailable one finger falls back to
  the mouse.
* Release: the display is detached again when the device leaves.

## Known gaps

* No per-monitor scale control. Set the scale once in Settings > Display;
  Windows remembers it for the virtual monitor.
* Anything not in the list above is unverified: especially desktop
  duplication of a virtual monitor, `d3d11convert` scaling, the frame-rate
  caps, and `InjectTouchInput` from a non-elevated process.
