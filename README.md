# Sidescreen

Use a phone or tablet as a wireless extra monitor for your PC, a bit like Sidecar
on macOS. The PC makes a real extra monitor for each device, sized to that
device's screen. You drag windows onto it, and touch on the device controls the PC.

**Status: v0.1.3, early release.** It works on Linux (GNOME on Wayland). The
Windows code is written but has never been run, so treat it as unfinished.
See [Known limits](#known-limits).

## How it works

1. You run `sidescreen` on the PC. It prints a LAN address and a QR code.
2. On the phone or tablet, open that address in the browser. There is nothing to install.
3. The device shows up on the PC's admin page, `http://localhost:3070/admin`.
   Click **Pair**, then type the 4-digit code the device shows.
4. A new monitor appears next to your main one, and its picture streams to the
   device. The device remembers the pairing, so next time it just reconnects.

Several devices can be connected at once. Each gets its own monitor. **Unpair** on the admin page
revokes a device and closes its monitor at once. Devices that are paired but not connected are listed
too, so a lost phone can be forgotten.

The admin page (also shown by the app window) is only reachable from the PC itself. Devices on the network can
open the client page and ask to pair, and nothing more.

## Requirements (Linux)

* GNOME on Wayland. This release was built and tested on Fedora 45 with GNOME 50.
  It uses GNOME's own virtual-monitor and remote-input services, so other
  desktops (KDE, Sway) do not work yet.
* PipeWire, and these GStreamer plugin packages. On Fedora:

  ```
  sudo dnf install gstreamer1-plugins-base gstreamer1-plugins-good \
      gstreamer1-plugins-bad-free pipewire-gstreamer libnice-gstreamer1
  ```

  The H.264 encoder (`x264enc`) is in `gstreamer1-plugins-ugly`, which on Fedora
  comes from [RPM Fusion](https://rpmfusion.org/) (free repository).
* A phone or tablet on the same network with a current browser that plays H.264
  over WebRTC. Tested with Chromium on the PC. The author also tried it on a real
  phone; iPhone/iPad Safari has not been tried.

## Install as an app (Fedora RPM)

Each release includes an RPM. To build it yourself, install the tool once with
`cargo install cargo-generate-rpm` (it lands in `~/.cargo/bin`, so add that to your
`PATH`), then run `scripts/build-rpm.sh`; the package is written to `dist/`.
Installing it gives you a **Sidescreen** entry in the app menu:

```
sudo dnf install ./sidescreen-0.1.3-1.x86_64.rpm
```

Open Sidescreen from the menu. It starts the host in the background and opens the
admin in its own window, with the QR code and address for your phone at the top.
Closing the window leaves the host running so devices stay connected; use the menu
entry's **Quit Sidescreen** action to stop it. Logs: `journalctl --user -u sidescreen`.

The package pulls in the GStreamer plugins it needs, including the x264 encoder from
RPM Fusion. It also installs the GNOME extension; enable it once with
`gnome-extensions enable sidescreen@local` and log out and in.

## Run it

Download `sidescreen-0.1.3-linux-x86_64.tar.gz` from the
[releases page](https://github.com/Jadepat-C/sidescreen/releases), then:

```
tar xzf sidescreen-0.1.3-linux-x86_64.tar.gz
cd sidescreen-0.1.3-linux-x86_64
./sidescreen
```

The binary is built on Fedora 45 against its libraries. On an older distribution
it may not start; build it yourself (below).

### Choosing windows (optional, GNOME)

The admin page can send an open window to a device and bring it back. GNOME does
not let ordinary programs list or move other programs' windows, so this needs a
small GNOME Shell extension:

```
./extensions/gnome/install.sh
```

Then **log out and back in once**. Without it everything else still works, and the
Windows section of the admin page tells you the extension is missing. Details are in
[docs/gnome-extension.md](docs/gnome-extension.md).

### Where the extra monitors go (GNOME)

A new monitor appears to the right of your own. Drag it anywhere in **Settings, Displays**: to
the left, above or below, and along the edge to where you want it. Sidescreen remembers the side
and the offset for each device name. The arrangement stays when the device rotates or when other
devices come and go, and it comes back the next time that device connects. It is stored in
`~/.config/sidescreen/placement.json`.

* Two devices with the same name share one place.
* A device is placed against the block of your real monitors, not against another device.
* If GNOME refuses an arrangement (this can happen with real monitors of different sizes), that
  device goes back to the right of the real ones and the host logs a warning.
* Rearranging your own real monitors while a device is connected is not remembered until the
  next connection.

### If you added the page to your Home Screen

The icon opens the address you saved, which breaks if the PC's IP changes. The page's **Options**
button tests whether the device can reach the PC by its `.local` name instead, which survives an IP
change. See [docs/stable-address.md](docs/stable-address.md), including the firewall step Fedora needs
and the router-reservation alternative.

## Settings

Environment variables, set on the same line as the command:

| Variable | Default | What it does |
| --- | --- | --- |
| `SIDESCREEN_PORT` | `3070` | Port for the client page and the admin page. |
| `SIDESCREEN_MAX_MPIXELS` | `1.0` | Largest picture sent to a device, in megapixels. The phone or tablet's decoder is usually the limit. Bigger is sharper but can lag. |

Paired devices are stored in `~/.config/sidescreen/devices.json`, one line per
device (its secret token and its name). Unpair or forget them from the admin page.

## Build from source

You need Rust and the development packages for GStreamer, PipeWire and libnice.
On Fedora:

```
sudo dnf install gstreamer1-devel gstreamer1-plugins-base-devel \
    gstreamer1-plugins-bad-free-devel pipewire-devel libnice-gstreamer1
cargo build --release
./target/release/sidescreen
```

`scripts/package.sh` builds the release tarball.

## Known limits

* **No keyboard input** from the device yet. Touch, pen and mouse work.
* **No hardware video encoding.** Video is encoded in software (x264), which is
  fine for a couple of devices. Expect a few percent of one CPU core per
  device while the picture is still and more while it moves.
* **Wi-Fi quality matters.** A wired PC and a 5 GHz connection help a lot. The
  default 1.0 megapixel picture was chosen because bigger ones lagged on the
  author's phone.
* **The drawn cursor can lag** after the pointer jumps from one monitor to another.
  The real pointer position is correct.
* **Windows:** the code builds for Windows but has never been run there. Windows
  cannot create a monitor from a normal program, so it needs a virtual display
  driver installed. See [docs/windows.md](docs/windows.md). No Windows build is
  released.
* **Not tested:** iPhone/iPad Safari, Android Chrome, other GNOME versions, and the
  window picker together with tiling extensions such as Tiling Shell.
* If the host crashes on Linux, the extra monitors disappear within about a second.

## License

[MIT](LICENSE)
