# Lasso

A desktop client for KDE Connect, written in Rust and Slint. It pairs with the
KDE Connect Android app and runs on Linux and Windows.

## Build

Linux: `sh scripts/check.sh` or `mise run check` (format, Clippy, tests, build, Xvfb smoke test).

Windows:

- Rust (for example `mise use -g rust@stable`) and Visual Studio Build Tools
  with the C++ workload.
- Smart App Control must be off: it blocks the build scripts Cargo compiles.

```powershell
cargo build --release --bin lasso
.\target\release\lasso.exe
```

`LASSO_PREVIEW=1` starts the app with mock data and no engine.

## Phone setup

1. Install KDE Connect on the phone (Play Store or F-Droid).
2. Phone and computer on the same network. KDE Connect for Windows or Linux
   must not run at the same time: both use port 1716.
3. Allow `lasso.exe` in Windows Firewall when Windows asks.
4. Pair from the phone or from Lasso.

### Automatic clipboard from the phone (Android 10+)

Android blocks background apps from reading the clipboard, so by default you
must tap "Send Clipboard" on the phone. With USB debugging on, this lets KDE
Connect send it on its own
([KDE UserBase](https://userbase.kde.org/KDEConnect#Log_Reading)):

```sh
adb -d shell pm grant org.kde.kdeconnect_tp android.permission.READ_LOGS
adb -d shell appops set org.kde.kdeconnect_tp SYSTEM_ALERT_WINDOW allow
adb -d shell am force-stop org.kde.kdeconnect_tp
```

`READ_LOGS` lets the app read the system log, which can hold data from other
apps. To undo:

```sh
adb -d shell pm revoke org.kde.kdeconnect_tp android.permission.READ_LOGS
adb -d shell appops set org.kde.kdeconnect_tp SYSTEM_ALERT_WINDOW default
```

On Windows, if `adb devices` stays empty for a phone whose driver shows as
"ADB Interface" (for example vivo), the interface lacks the Android device
interface GUID. Add `DeviceInterfaceGUIDs` =
`{F72FE0D4-CBCB-407d-8814-9ED673D0DD6B}` (REG_MULTI_SZ) under the device's
`Device Parameters` key and restart the device.

## More

- `DESIGN.md`: design, architecture and the feature roadmap.
- `AGENTS.md`: rules for working on the code.
- `crates/kdeconnect-core/VENDOR.md`: changes to the vendored engine.
