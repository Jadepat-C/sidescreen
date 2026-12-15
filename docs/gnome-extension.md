# Choosing windows on GNOME (the Sidescreen extension)

The admin page can send an open window to a phone's or tablet's monitor, and
bring it back. On GNOME with Wayland no ordinary program is allowed to list or
move other programs' windows (GNOME refuses the call with "not allowed"), so
Sidescreen ships a very small GNOME Shell extension that does it.

## Install

```
extensions/gnome/install.sh
```

then **log out and back in once**. Wayland only loads a new extension at login.
Check it with:

```
gnome-extensions info sidescreen@local     # State: ACTIVE
```

Until it is active the admin page says so, and everything else keeps working.
Remove it any time with `gnome-extensions uninstall sidescreen@local`.

## What it can do

It exports one D-Bus service on your session bus, `org.sidescreen.Shell`:

* list the normal windows (title, application, which monitor)
* move a window onto the monitor at a given point, optionally maximised
* activate a window

It changes nothing else, listens to nothing, and only your own session can
reach it. Supported GNOME Shell version: 50 (see `metadata.json`).

## Notes

* Sending a window to a device maximises it there, which suits a phone. Bringing
  it back to the PC restores its previous size.
* Tiling extensions (for example Tiling Shell) may tile a window that arrives on
  the device's monitor. That interaction has not been tried.
* When a device disconnects its monitor disappears and GNOME moves any windows on
  it to your other monitors.
