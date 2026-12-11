# Droidport

Android on Windows, two ways at once:

- **Android Phone**: a phone in a window. It shows Android's own home screen, app drawer,
  notifications, Play Store and Settings, with a power button. **On** resumes Android in
  about 4 s, right where you left it. **Off** saves everything and frees the memory.
- **Apps as Windows apps**: each app installed from a file gets its own resizable window,
  Start Menu entry, taskbar identity and "Installed apps" entry.

Both are the same Android (the newest release with Google Play by default; Android 17
today), so an app is in the same state either way. **Droidport is one program,
`Droidport.exe` (about 9 MB)**: it installs itself, sets up Android, runs the phone and every
app window, and doubles as the command line. It needs no Java, Android Studio, `adb.exe` or
admin rights.

```
Droidport.exe                        # double-click: installs, downloads Android, opens the phone
droidport phone                      # or Start Menu → "Android Phone"
droidport install SomeApp.apk        # or drop .apk / .apks / .xapk / .apkm on the phone, or double-click
droidport config --ram 6             # phone memory / processors / storage / camera / clipboard
droidport android latest             # move an existing phone to the newest Android
```

## Install on a new PC

Download `Droidport.exe` and open it. The setup window:

1. checks the PC (Windows, memory, disk space, virtualization, graphics) and says plainly
   if something stops Android from running here;
2. asks you to accept the Android Software Development Kit License, because Android itself
   (Google's emulator and the newest Android with Google Play, about 2.6 GB) is downloaded
   from Google;
3. on **Install**, installs Droidport for you only (no administrator rights), downloads
   Android with progress, speed and time left, and opens **Android Phone**. Its first start
   takes a few minutes; then open Play Store and sign in with a Google account.

If Windows Hypervisor Platform is off, setup turns it on (one administrator prompt) and
offers to restart; after the restart, open **Android Phone** from the Start Menu.

Installing puts:

| What | Where |
|---|---|
| The program | `%LOCALAPPDATA%\Programs\Droidport\Droidport.exe` |
| The `droidport` command | `…\Droidport\bin\droidport.exe`, on your PATH (the same program marked as a console program, so terminals wait for it) |
| Start Menu | **Android Phone**, plus an entry for every app installed from a file |
| Settings › Apps › Installed apps | **Droidport** (Uninstall), plus every app installed from a file |
| File associations | "Install with Droidport" for `.apk`, `.apks`, `.xapk`, `.apkm` |
| Android and its data | `%LOCALAPPDATA%\Droidport` |

**Updating:** open a newer `Droidport.exe`. It shows what is kept (the phone, its apps and
data, settings, shortcuts), turns the phone off, replaces the program and turns the phone on
again, in seconds.

**Uninstalling:** Settings › Apps › Installed apps › Droidport › Uninstall. It asks whether
to delete Android and everything on it too, or keep it for a later install.
`Droidport.exe --uninstall --quiet` removes the program and keeps Android's data.

**Unattended installs** (scripts, package managers): `Droidport.exe --install --quiet`
installs the program without any window. Android is set up the first time someone opens
Android Phone, after they accept Google's license.

The command line still sets everything up without a window: `droidport doctor` checks the
PC, and `droidport setup [--accept-licenses]` downloads Android and boots it once.

## Requirements

| | Minimum | Recommended |
|---|---|---|
| Windows | 64-bit Windows 10 1809 or Windows 11, on an x64 (Intel/AMD) CPU | Windows 11 |
| Virtualization | VT-x / AMD-V on in firmware; Windows Hypervisor Platform (setup turns it on) | |
| Memory | 8 GB (the phone gets 2–3 GB) | 16 GB or more (the phone gets 8 GB; adjustable) |
| Disk | about 20 GB free | 30 GB or more on an SSD |
| Graphics | none needed (CPU rendering fallback) | any DirectX 11 GPU |
| Network | for the one-time download | |

Administrator rights are needed only once, to turn on Windows Hypervisor Platform. Windows
on ARM and 32-bit Windows can't run the Android VM; `droidport doctor` says so and explains
why.

**Disk use:** emulator ≈ 1.1 GB, Android 17 image ≈ 2.6 GB, the phone's storage (sparse: it
grows as the phone fills up), and a saved state as large as the phone's memory (8 GB by
default).

## Measured on the development PC

AMD Ryzen AI 7 PRO 350, Radeon 860M, 56 GB RAM, Windows 11 26H2, release build:

| | |
|---|---|
| Binary | `Droidport.exe` 8.6 MB (static, only system DLLs; icon, manifest and version embedded) |
| Install or update the program (setup window → phone back on) | 5–13 s |
| One-time setup (Android runtime already on disk) | 83 s (73 s first Android boot) |
| Start Menu click → app on screen, Android hibernated | **6.6–9.7 s** (VM restore ≈ 4.3 s) |
| Start Menu click → app on screen, Android running, first time | **1.45 s** (window in 28 ms) |
| Re-opening an app | **0.47 s** |
| Hibernate (save Android RAM to disk, free memory) | 2.5–4.3 s |
| Phone off → on (resume where it was, Chrome open) | **saved 4.7 s, resumed 3.1 s** |
| Phone memory change (e.g. 4 → 6 GB, data kept) | ≈ 60 s (save + full boot) |
| Change to Android 17 with Google Play (2.6 GB already downloaded, 128 GB storage) | 264 s (first boot 233 s) |
| Mouse wheel → Android scrolls | one `cmd input` call, ≈ 20–50 ms |
| Idle app window | 0 frames, 0 CPU (damage-driven frames) |
| Broker process | ≈ 57 MB RAM, < 0.5 s CPU per launch |
| `adb` command over the native client | ≈ 7 ms connect, ≈ 20 ms per shell call |
| Resize an app window | display reconfigured in ≈ 3 ms, app keeps running |

## How it works

```mermaid
flowchart LR
    subgraph Windows
      SM[Start Menu / .apk double-click] --> W[Droidport.exe]
      CLI[droidport command<br/>console twin] -- named pipe --> B
      W -- named pipe / becomes --> B[Broker]
      B --> A1[App window 1<br/>DirectComposition surface]
      B --> A2[App window 2]
      B --> A3[App window 3]
    end
    subgraph "Android VM (Android Emulator engine, WHPX)"
      D1[Virtual display 1] ; D2[Virtual display 2] ; D3[Virtual display 3]
      ADBD[adbd] ; WM[Window manager]
    end
    B -- gRPC + token: displays, input stream, VM state --> D1
    D1 -- frames written into shared memory section --> A1
    B -- native ADB protocol --> ADBD
    WM -- wm_* event log --> B
```

**One program, two faces.** `Droidport.exe` is a windowed program: double-clicked, it
installs, updates or sets up (the setup window), then opens the phone; shortcuts, file
associations and Installed apps run it with a verb (`phone`, `launch <package>`,
`install <file>`, `uninstall <package>`, `--uninstall`). Installing also writes
`bin\droidport.exe`: the same bytes with the PE header's subsystem set to "console" (and any
signature dropped, since it would no longer match). That copy is the `droidport` command:
the program reads its own header to know which one it is. Run with CLI arguments from a
terminal, the windowed program also answers there, but terminals don't wait for windowed
programs, so `droidport` is the better way.

**One per-user broker.** Whatever starts Droidport hands its request to the running broker
through a per-user named pipe (remote clients rejected) and exits, or becomes the broker.
The broker owns the VM, the phone window, the display slots, every app window and the task
router. If Android was started just to open an app, it hibernates after 10 minutes with
nothing open and the broker exits. A phone you turned on stays on until you turn it off.

## The Android Phone

The phone window streams Android's main display (display 0, 1080×1920), the one that has
the launcher, status bar and notification shade, into a letterboxed screen. Below it is a
button bar (each button has a tooltip):

- **Power**: on resumes Android (about 4 s from its saved state, or a full boot); off saves
  it and frees its memory. A click on the "off" screen also turns it on.
- **Rotate**: turns the phone between portrait and landscape. The window turns with it,
  keeping the screen the same size. The home screen gets its real landscape layout: Droidport
  turns on the launcher's "Landscape mode" once (directly in its preferences on images with
  root, otherwise by flipping the switch in the launcher's settings, as a person would).
  Apps that insist on the other orientation are letterboxed rather than turning the phone.
- **Back / Home / Recents** are sent to the phone's display even when another window had
  Android's focus.
- **All apps** opens the app drawer, and **Settings** opens Android's Settings.
- **⋯**: install an app from a file, manage apps on Windows, phone settings, power.

**A bigger window shows more, not bigger icons.** At its default size the phone uses
Android's own density (320 dpi). Maximize or enlarge the window and, once you let go,
Android's density drops by the same factor (in 8-dpi steps, down to 120). Icons and text
keep their size and the extra space shows more content, so a maximized phone gets a
tablet-style layout. Shrinking the window below its default size zooms out instead. While
dragging a window edge the picture simply stretches, and Android re-lays out once at the end.

**Mouse and keyboard**

| Input | On the phone (and in app windows) |
|---|---|
| Left click / drag | Tap / swipe |
| Right click | Long press (context menus) |
| Wheel, tilt wheel | Android's own mouse scrolling at the pointer (lists, pages, maps) |
| Shift + wheel | Scroll sideways |
| Ctrl + wheel | Zoom: a two-finger pinch around the pointer |
| Mouse back / forward buttons | Back / forward |
| Touch screen, pen | Real multi-touch |
| Keyboard | Types into Android: shortcuts such as Ctrl+A/C/V/Z, arrows, Home/End, function keys |
| Esc | Back |
| Ctrl+C / Ctrl+V across Windows and Android | The clipboard is shared (text), both ways |

Wheel input is sent with Android's `cmd input mouse … scroll`. The emulator's own wheel
events need a virtual mouse device that the image doesn't have, so it drops them. Fast
spins are combined while a send is in flight, so scrolling keeps up. Drop app files onto
the phone to install them.

Apps opened on the phone stay on the phone. The router leaves display 0 alone while the
phone is open. Apps opened from the Start Menu get their own windows.

**Restoring at sign-in.** While the phone is on, the broker registers with Windows' own
app-restart mechanism (`RegisterApplicationRestart`). If Windows has "Automatically save my
restartable apps and restart them when I sign back in" turned on (Settings → Accounts →
Sign-in options), the phone comes back on after a restart. Droidport never writes a `Run`
registry key: an unsigned program doing that is quarantined by Microsoft Defender as
`Behavior:Win32/Persistence.A!ml`.

## Phone settings

⋯ → **Phone settings**, the notification-area menu, or `droidport config` set the phone's:

| Setting | Choices | Applying it |
|---|---|---|
| Memory | 2–16 GB, always leaving Windows at least 4 GB | Restarts the phone with a full boot; everything kept |
| Processors | 2–6, up to the PC's count (the emulator's limit is 6) | Restarts the phone with a full boot; everything kept |
| Storage | 8, 16, 32, 64 or 128 GB (default 16 on new setups) | **Resets the phone** after a confirmation |
| Camera and microphone | On (default) or off. The PC's webcam is Android's front camera, the back camera is the emulator's synthetic one, and the microphone is the PC's. Android asks per app; Windows shows its camera/microphone indicators while they are in use | Restarts the phone with a full boot; everything kept |
| Clipboard | Shared with Windows (default) or not: text copied on one side pastes on the other | At once, no restart |

Before a restart, Droidport flushes Android's caches (`sync`) and saves it, so nothing is
lost to the full boot.

Storage can't be resized in place. Android encrypts its data partition, so Windows can't
resize it, and Android's online resize stops at about 10 GB. A new size therefore uses the
emulator's `-wipe-data`. Droidport keeps a copy (or hard link) of every app file it
installed, so afterwards it installs those apps again and keeps their Start Menu entries.
Apps from Google Play must be installed again from Play.

## Android version

`droidport android` shows which Android the phone runs and the newest one available.
`droidport android latest` (or `droidport android 37.0`, plus `--store play|open`) changes it:

1. downloads the image, and the emulator too if the image needs a newer one, into
   Droidport's own SDK (an Android Studio SDK is never modified);
2. turns the phone off and keeps the current phone as a backup folder
   (`%LOCALAPPDATA%\Droidport\avd\droidport.avd.backup-android15-<date>`). Delete it once you
   don't need it; it is as large as the old phone;
3. starts a fresh phone with the same memory, processors and storage, and installs the apps
   that were installed from files on this PC again. Data inside apps and sign-ins are not
   carried over: a different system image can't take over another one's storage.

The newest *released* x86_64 image with standard 4 KB memory pages is chosen (Android 17,
API 37.0, today). Previews (`38.0-beta1`), canaries and the 16 KB-page-only builds
(`37.1`, `37.2`) are skipped: on 16 KB-page Android, older apps with native code fail or run
in a compatibility mode. Google Play images are locked "user" builds without root. Droidport
needs no root: it reaches Android through the emulator's pre-authorized ADB key.

## Keeping your data safe

The emulator's quickboot snapshot covers both RAM and disks. Loading a snapshot that isn't
cleanly saved fails only *after* the emulator has rolled every disk back to the last save,
and then it boots anyway. This silently erases everything since that save; it is how an app
installed earlier disappeared during development. Droidport therefore:

- resumes only from a complete, cleanly saved snapshot. If the snapshot is missing or
  incomplete, `ram.img.dirty` is present, or Droidport's own "saving" marker shows an
  interrupted save, it does a full boot from the current disks (`-no-snapshot-load`). It
  never rolls back.
- saves Android when Windows shuts down, restarts or signs out. The broker is first in the
  shutdown order and holds a shutdown block reason while saving. If Windows forces the
  shutdown anyway, the next start detects the interrupted save and does a full boot.
- repairs a VM that restored into a hung state (booted, but `adbd` silent) by stopping it
  without saving and doing one full boot from the current disks.
- turns off guest Vulkan (`-feature -Vulkan`). When Chromium/WebView creates a Vulkan
  instance (the Google search bar is enough), the emulator refuses to save at all
  (`UNSUPPORTED_VK_APP`). Apps render through OpenGL ES instead.
- keeps the file each app was installed from. If Android loses an app, opening it reinstalls
  it, and the manager shows it as "Missing in Android (Open restores it)".

`apps/examples/lifecycle_datasafety.rs` replays these situations against a throwaway VM:

- kill during a session;
- kill in the middle of a save;
- the repair path;
- storage growth and reset.

For each it reports which data survived. After the fixes, everything written before the
stop survives every case. Only writes from the last moment before a hard kill are lost, as
when a phone loses power.

**Android engine.** Google's Android Emulator (QEMU + WHPX/AEHD, gfxstream GPU passthrough)
runs headless with its UI hidden. Droidport uses a private AVD and user home under
`%LOCALAPPDATA%\Droidport`, so it never touches, or conflicts with, an Android Studio setup.
It reuses an existing SDK read-only when it finds one.

**One Android display per app window.** Each window gets one of the emulator's
hot-pluggable virtual displays, sized in place to the window's client area at the window's
DPI (Android density follows Windows scaling). The app is started on that display in
fullscreen mode. Resizing a window reconfigures the display in about 3 ms, and Android lays
the app out again for the new size.

**Frames without video encoding and without overlays.** The emulator renders each display
directly into a pagefile-backed section the broker creates (`MMAP` transport, `SHM_` naming).
gRPC carries only a ~100-byte notification per frame. The pump copies each announced frame
out right away into a small buffer pool. The window then uploads it into a
**DirectComposition surface**, which DWM composites like ordinary app content. A transform
scales it to the window, and there is a GDI fallback, forced with `DROIDPORT_RENDERER=gdi`.

Flip-model swapchains are deliberately not used. Windows can promote them to hardware
overlay planes (MPO), and on some GPU/driver/panel combinations that caused blocky garbage
that showed on the panel but never appeared in screenshots. With composition surfaces, what
the panel shows is what a screenshot captures, on every PC. Frames are damage-driven, so an
idle app costs nothing. Compared with the usual scrcpy pipeline there is no H.264 encode or
decode and no added latency.

**Input.** Each window sends its input over one long-lived `streamInputEvent` gRPC call:

- Touch and pen give real multi-touch.
- Left mouse button acts as a touch.
- Right button is a long-press (context menu).
- The mouse back button and Esc act as Android Back.
- The wheel scrolls.
- Keyboard input goes through Windows scan codes.
- F11 toggles fullscreen.

Each display slot has its own virtio touchscreen bound to it (`SUPPORTS_TOUCH`), so input
goes to the right app.

**Task router.** The broker follows Android's window-manager event log (`wm_create_task`,
`wm_create_activity`, `wm_new_intent`, `wm_task_moved`, `wm_task_removed`):

- If an app opens somewhere else (a notification, a link into another app, a share
  target), it is moved into its own window, or a new window is created for it. The
  exception is an app opened on the phone while the phone window is open, which stays
  on the phone.
- When an app's last task goes away, its window closes.

**Native ADB.** A small async ADB wire-protocol client talks straight to the guest's
`adbd`. It multiplexes streams over one TCP connection, supports RSA auth with the
emulator-provisioned key, uses shell v2 with exit codes, and streams installs into a
`pm install-create/-write/-commit` session (split APKs included). No `adb.exe` or ADB server
runs, so it cannot interfere with a developer's ADB.

**Hibernation instead of shutdown.** Stopping Android saves a quickboot snapshot. The
next start restores RAM and device state in about 4 s instead of a 1–2 minute cold boot.
Two details make the snapshot reliably loadable:

- All secondary displays are removed before saving.
- `config.ini` is normalised before each start. The emulator persists display slots
  there, and a mismatch silently forces a cold boot.

**Power.** While no Android window has focus, the VM process runs under EcoQoS (efficiency
cores, low clocks) at below-normal priority. Focusing an Android window restores full speed
immediately.

**Windows integration.** For each app, Droidport renders its icon itself: adaptive icons,
VectorDrawables with gradients and clip paths, layer-lists and shapes, and bitmaps in
shrunk APKs without file extensions. It writes the result as a multi-size `.ico`. Each app
also gets:

- a Start Menu shortcut whose AppUserModelID matches the app window, so taskbar grouping,
  pinning and relaunch work;
- an entry in Settings → Apps → Installed apps, so uninstalling works like a Windows app.

`.apk`, `.apks`, `.xapk` and `.apkm` files get "Install with Droidport". All of this is
per-user (HKCU).

**Setup without sdkmanager or a JDK.** `droidport setup` reads Google's repository manifests
directly. It downloads the emulator and the system image in parallel over resumable
multi-connection range requests, verifies SHA-1, extracts with one worker per core, and
writes a tuned AVD.

## Generic across Windows PCs

`droidport doctor` probes the machine:

- architecture
- firmware virtualization
- Hyper-V / WHPX / AEHD
- RAM
- GPUs (DXGI)
- whether this is a Remote Desktop session
- free disk space
- any Android SDKs already present

It then prints a plan with concrete fixes:

| Host | What Droidport does |
|---|---|
| x64, WHPX available (Windows 11, Hyper-V/VBS on) | Local Android VM, host GPU |
| x64, virtualization off in firmware | Explains how to enable VT-x/SVM; Device backend until then |
| x64, Hypervisor Platform feature off | `droidport setup --enable-hypervisor` (one UAC prompt + reboot) |
| Remote Desktop session / no hardware GPU | VM with SwiftShader CPU rendering; WARP / GDI presenter |
| ≤ 6 GB / ≤ 12 GB / more RAM | VM gets 2 / 3 / 4 GB; cores = half the threads, 2–4 (both adjustable in Phone settings) |
| Windows on ARM, 32-bit Windows | Device backend (Google ships no Windows ARM64 emulator) |
| Android Studio already installed | Its emulator and an image are reused read-only if the image is the store and version wanted; otherwise Droidport downloads into its own SDK |

**ARM-only apps** run on x64 PCs too. Google's x86_64 images (API 30 and later, including
Android 17 with Google Play) include Google's ARM64→x86_64 binary translation
(`libndk_translation`). Droidport prefers such images and picks the matching split APK
(native ABI first, translated ABI second). It refuses packages whose native code can't
run, with a clear message.

**Google Play** is the default store (`--store play`). Use `--store open` for a lighter
image without the Play Store, and use F-Droid or sideloading instead.

## Commands

```
droidport doctor [--json]            Check this PC and show the plan
droidport setup [--store play|open] [--android <level>] [--accept-licenses] [--enable-hypervisor] [--no-associate]
droidport android [latest|<level>] [--store play|open] [--yes]   Show or change the phone's Android
droidport phone [open|on|off|portrait|landscape|rotate]          The phone window; power; turn it
droidport config [--ram GB] [--cores N] [--storage GB] [--camera-mic on|off] [--clipboard on|off] [--yes]
droidport install <file.apk|.apks|.xapk|.apkm> [--no-launch]
droidport launch <package|label>     droidport uninstall <package|label>
droidport manage                     Manager window (Start Menu entries, Windows uninstall, restore)
droidport list | sync | status | hibernate | stop
droidport inspect <file.apk>...      Package info + extracted icon
droidport shell <command...>         Shell command inside Android
droidport relink | unregister        Re-create / remove shortcuts and registry entries
```

Data lives in `%LOCALAPPDATA%\Droidport` (override with `DROIDPORT_HOME`). Logs are in
`…\Droidport\logs`; the last three emulator logs are kept (`emulator.1.log` is the newest).

## Building

```
cd apps
cargo build --release      # apps\target\release\droidport.exe: publish it as Droidport.exe
cargo test --lib           # 49 unit tests: ADB framing/auth, AXML/ARSC, manifests, icons, splits,
                           # planner, image choice and settings choices, router parsing, slot math,
                           # snapshot trust rules, phone letterbox/rotation/input mapping, density,
                           # wheel and pinch geometry, launcher-settings parsing, clipboard echo rules,
                           # console-twin PE patching, PATH editing, IPC
cargo build --release --example lifecycle_datasafety   # VM lifecycle data-safety harness
```

Rust stable, `x86_64-pc-windows-gnu`. `protoc` is vendored. The emulator's gRPC protos are in
`apps/proto/`. `apps/build.rs` compiles `apps/assets/` (icon, application manifest, version
information) with `windres` (MSYS2 mingw-w64 binutils, or set `WINDRES`). Without it the
program still builds and works, but Explorer shows a generic icon.

## Publishing

The GitHub Actions workflow `.github/workflows/release.yml` runs unit tests, builds the
release binary with embedded resources, generates `Droidport.exe.sha256`, and publishes both
to GitHub Releases automatically when pushing a `v*` tag (for example `git tag v0.2.0 && git push origin v0.2.0`) or via manual **Actions → Release Droidport.exe → Run workflow**.

For local/signed releases:

1. Build from `apps\`, then copy `apps\target\release\droidport.exe` to `Droidport.exe`.
2. **Sign it** (Authenticode, SHA-256, with a timestamp). Unsigned downloads get Microsoft
   Defender SmartScreen's "Windows protected your PC" warning, and people have to choose
   *More info › Run anyway*. An OV or EV code-signing certificate, or Azure Trusted Signing,
   works with `signtool sign /fd sha256 /tr <timestamp URL> /td sha256 Droidport.exe`.
   Reputation builds up per certificate as people download it.
3. Publish it, for example as a GitHub release asset with its SHA-256. For WinGet, the
   unattended switches are `--install --quiet` and `--uninstall --quiet`.
4. Check the terms first: Droidport doesn't redistribute Google's software (each PC
   downloads it from Google after its user accepts the Android Software Development Kit
   License), but that license is written for developing Android apps. Offering Droidport to
   the public as a way to run Android apps deserves a legal review of those terms, and of
   the Google Play images in particular.

## Source map

| Path | Purpose |
|---|---|
| `apps/src/probe.rs`, `apps/src/plan.rs` | Host capability probe and backend / VM-profile planner |
| `apps/src/sdk/` | Java-free provisioner (manifests, parallel resumable download, SHA-1, extraction, AVD) |
| `apps/src/emu/` | Emulator discovery, launch, token-auth gRPC client, hibernation, config canonicalisation |
| `apps/src/adb/` | Native ADB protocol client + RSA auth |
| `apps/src/apk/` | Binary XML, `resources.arsc`, manifest model, icon renderer, split/bundle selection |
| `apps/src/pkg.rs` | Streaming installs, uninstall, launcher resolution, start on display |
| `apps/src/host/` | Broker: VM lifecycle, display slots, frame pump, DirectComposition/GDI presenter, app windows, task router, tray |
| `apps/src/host/phone.rs`, `apps/src/host/settings.rs`, `apps/src/host/manager.rs` | Android Phone window, Phone settings dialog, apps manager |
| `apps/src/host/setup_ui.rs` | The setup window (install, update, Android download), custom-drawn |
| `apps/src/install.rs`, `apps/src/setup.rs` | Installing / updating / removing the program; getting Android ready |
| `apps/src/host/gesture.rs`, `apps/src/host/clipboard.rs` | Mouse gestures made of touches (Ctrl+wheel pinch), shared clipboard |
| `apps/src/shell/` | Start Menu shortcuts (AUMID), Installed-apps entries, file associations, icons |
| `apps/src/ipc.rs`, `apps/src/cli.rs` | Named-pipe protocol and CLI |

## Limits and next steps

- **Device backend** (ARM64 / no-virtualization PCs): the planner already routes these
  PCs and explains what to do, but the backend itself is not built yet. The design is one
  scrcpy virtual display per app window on a USB or Wi-Fi Android 11+ phone, behind the
  same window, router and shell layers.
- Up to **3 app windows are live at once** (the emulator's user-configurable display
  count). Further windows stay open; the least recently focused one pauses and resumes
  when clicked.
- Apps that use DRM (`FLAG_SECURE`/Widevine L1) or Play Integrity hardware attestation will
  not work in any emulator-based runtime.
- Guest Vulkan is off so the phone can always be saved; apps that only support Vulkan
  (rare: almost all use OpenGL ES or fall back to it) won't start.
- Apps that insist on one orientation are letterboxed when the phone is turned the other way;
  open them from the Start Menu for a window of their own.
- Changing the phone's storage resets it (see Phone settings); so does changing its Android
  version (see Android version).
- Until it is signed (see Publishing), the program is unsigned. Antivirus heuristics may be
  wary of unsigned programs, so Droidport avoids startup persistence (no `Run` keys) and uses
  Windows' restart-apps mechanism.
- Keys reach Android as physical key positions on a US layout. Characters from other
  Windows keyboard layouts, input methods (IME) and the emoji panel don't arrive as typed;
  paste them instead (the clipboard is shared). Only text crosses the clipboard, not images.
- On images without root, the landscape home screen is switched on by finding the
  launcher's "Landscape mode" / "Allow home screen rotation" setting by its English title.
  With Android in another language, turn it on once in the launcher's settings (long-press
  the home screen → Home settings).
- Dragging files other than apps into Android is not wired up yet.
