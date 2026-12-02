# jitserverd

A headless, SideJITServer-compatible JIT server for iOS/iPadOS **26 and 27 (TXM devices)**.

It reuses the device and script code from
[JITserver](https://github.com/CelloSerenity/JITserver) (AGPL-3.0; `src/device.rs`,
`src/scripts.rs` and `scripts/*.js` are copied from it, with a few functions made `pub`).
The new part is `src/main.rs`: a small HTTP server and a CLI that mirror SideJITServer.

**Status: written without being able to compile it. Expect to fix a compile error or two.**

## Build (on the laptop, as your normal user)
    ./build.sh
    sudo install -m 0755 target/release/jitserverd /usr/local/bin/jitserverd

## Use (same flags as SideJITServer)
    jitserverd --pair          # pair with the USB-connected device, then run
    jitserverd                 # run on port 8080
    jitserverd -P 9000 -vv
    jitserverd --script universal.js     # NEW: default script for iOS 26+

Needs `usbmuxd` running (and `netmuxd` instead for Wi-Fi-only devices).
It does not need root: it talks to usbmuxd's socket.

## LiveContainer
Settings > JIT: enabler **SideJITServer/JITStreamer 2.0**,
Address `http://LAPTOP_IP:8080`, UDID from `idevice_id -l`.
Enable "Launch with JIT" for the app, tap Run, and leave the "Waiting for JIT" screen open.

On iOS 26+ the JIT script has to match the app you run inside LiveContainer. LiveContainer
can't tell the server which one, so the server uses a default script:
    curl http://LAPTOP_IP:8080/scripts               # list + current default
    curl http://LAPTOP_IP:8080/script/Geode.js       # change the default
    curl "http://LAPTOP_IP:8080/UDID/BUNDLE?script=legacy.js"   # one-off
Custom scripts: put `.js` files in `~/.local/share/JITserver/scripts`.

## Run at boot
    sudo cp jitserverd.service /etc/systemd/system/    # edit User= if needed
    sudo systemctl enable --now jitserverd
    journalctl -u jitserverd -f

## Not implemented
- mDNS/Bonjour advertising (used by the iOS Shortcut for discovery)
- `--tunnel` / `--timeout` are accepted and ignored (there is no pymobiledevice3 tunnel)
