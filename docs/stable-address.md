# Keeping a home-screen app working when the PC's IP changes

If you added the Sidescreen page to your phone's Home Screen, that icon opens the
address you saved, for example `http://192.168.1.20:3070`. Most home networks hand
the PC a different IP address from time to time. When that happens the icon opens an
error page, and nothing inside the page can fix that, because the page itself no
longer loads. The fix has to be a better address, and there are two.

## 1. Use the PC's name

The PC announces its name on the network (mDNS), so `http://<pc-name>.local:3070`
keeps pointing at it whatever its IP is. The admin page and the startup banner show
the exact address.

Whether a device can use that name depends on the device and the PC's firewall, so
the page has a test:

1. On the phone or tablet, open the page and tap **Options**. (While a monitor is
   showing, tap with three fingers first to bring up the buttons.)
2. Tap **Test this device**. It says whether this device can reach the PC by name.
3. If it can, follow the steps it shows: open the name address, add it to the Home
   Screen, and delete the old icon.

If the test fails there are two usual causes.

**The PC's firewall blocks name lookups.** On Fedora and other firewalld systems:

```
sudo firewall-cmd --permanent --add-service=mdns
sudo firewall-cmd --reload
```

Check this first: run `firewall-cmd --list-services`, and if `mdns` is missing from the list for your
active zone, the command above adds it.

**The device can't look up `.local` names.** Some Android versions can't. Use the next
fix there.

## 2. Reserve the IP in your router

In your router's DHCP settings, reserve the PC's current IP for the PC. The admin
page shows the IP and the PC's hardware address, which is what routers ask for.
This works for every device and needs nothing from the PC. If the PC uses a private
(randomised) Wi-Fi address, the reservation only holds while that address stays the
same for that network.

## Pairing is per address

A device's pairing is stored by the browser for one address. A device opened at a new
address, by name or by a new IP, has to be paired once more there. The old pairing
stays on the PC and shows on the admin page under **Paired, not connected**, where
**Forget** removes it.
