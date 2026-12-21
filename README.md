# LowCast: low-latency screen casting from a PC to Android phones and TVs

Cast your Windows, macOS or Linux screen (with sound) to an Android TV, phone or tablet on
the same network. It finds receivers by itself, matches their resolution, and keeps the
delay low. By [Shubham Singh](https://github.com/shubhamkuwarbi10-ai), MIT licensed.

## Download

Get the files from the [latest release](https://github.com/shubhamkuwarbi10-ai/lowcast/releases/latest):

| You have | Download | Then |
|---|---|---|
| Android TV / phone / tablet (the receiver) | `LowCast-…-android.apk` | Install it (see "Installing on a TV" below) and open **LowCast** |
| Windows 10/11 (64-bit) | `LowCast-…-windows-x64.zip` | Unzip and run `lowcast-app.exe`, or right-click `install.ps1` → **Run with PowerShell** to install it with Start menu and desktop shortcuts (no admin needed; `install.ps1 -Uninstall` removes it) |
| macOS 11+ (Apple silicon and Intel) | `LowCast-…-macos-universal.zip` | Unzip, right-click **LowCast.app** → Open (it is not notarized), allow Screen Recording |
| Linux x64 (X11; Wayland via kmsgrab) | `LowCast-…-linux-x64.tar.gz` | Extract, run `./lowcast-app` |

Every PC also needs **FFmpeg 6.1 or newer** (it does the screen capture and encoding):
Windows `winget install Gyan.FFmpeg`, macOS `brew install ffmpeg`, Debian/Ubuntu `sudo apt install ffmpeg`.

**Installing on a TV:** either enable *Developer options → USB debugging* and run
`adb connect <tv-ip>:5555` then `adb install LowCast-…-android.apk` (accept the "Allow USB
debugging?" prompt on the TV), or install the free **Downloader** app on the TV and open the
APK's download link.

**What is tested:** the Windows app and the Android app (on a Sony BRAVIA, Android 14) were
used end to end. The macOS and Linux builds are compiled and unit-tested automatically, but
have not been tried on real screens yet; see "What was tested". Reports are welcome.

```
 PC (Windows / macOS / Linux)                         Android phone / Android TV
┌──────────────────────────────────────┐            ┌─────────────────────────────────┐
│ lowcast (Rust)                       │   mDNS     │ LowCast app (Kotlin)            │
│  ├─ finds receivers ◄────────────────┼────────────┼─ advertises _lowcast._tcp       │
│  ├─ reads panel size + decoder limits◄┼── TCP ────┼─ sends Hello (size, Hz, modes)  │
│  ├─ picks size / fps / codec         │            │                                 │
│  └─ FFmpeg child process             │            │                                 │
│      capture ─► GPU encoder ─► FLV ──┼─ frames ──►│ MediaCodec (HW) ─► SurfaceView  │
│      ddagrab / avfoundation / x11grab│            │  low-latency mode, newest frame │
│      NVENC / QSV / AMF / VT / VA-API │            │  only, Wi-Fi low-latency lock   │
│  └─ system audio (WASAPI loopback /  │            │                                 │
│     PulseAudio monitor) ─► raw PCM ──┼─ audio ───►│ AudioTrack (low-latency) + sync │
└──────────────────────────────────────┘            └─────────────────────────────────┘
```

## Quick start

**PC side**

1. Install FFmpeg 6.1 or newer so that `ffmpeg` is on your PATH.
   Windows: `winget install Gyan.FFmpeg`. macOS: `brew install ffmpeg`. Linux: your package manager.
2. Install Rust from https://rustup.rs, then build:
   ```
   cd sender
   cargo build --release        # target/release/lowcast-app(.exe) = window app
                                # target/release/lowcast(.exe)     = command line
   ```

**Android side**

1. Open the `android/` folder in Android Studio and press Run, or build from a terminal with
   `cd android && ./gradlew assembleRelease` (needs JDK 17 and the Android SDK).
2. For an Android TV, enable *Developer options → USB/Network debugging* on the TV, then:
   ```
   adb connect <tv-ip>:5555
   adb install app/build/outputs/apk/release/app-release.apk
   ```
3. Open **LowCast** on the TV or phone. It shows "ready" and its IP address.

**Cast with the window app**

Start `lowcast-app`. By default it shows only what most people need: devices, the cast
button, volume, screen, resolution, frame rate and sound. Turn on **Advanced** (top right)
for everything below: IP addresses, link numbers, live charts, bitrate, codec, encoder.
The window has three parts:

- **Devices** (left): every receiver on your network with its type (TV, phone, tablet, PC),
  screen size, IP address and **link quality**: signal bars, round-trip time and lost
  replies, plus whether the device is on Wi-Fi (with its signal) or Ethernet.
  Click one to select it, double-click to cast. Devices that discovery cannot see (some
  routers block it) can be added by IP address.
- **Cast / Stop / Switch** button and a live panel: frame rate, data rate, network wait,
  round trip, the receiver's network, each with a one-minute chart.
- **Settings:** screen, resolution (match the receiver with upscaling, never upscale,
  at most 1080p or 720p), frame rate (the receiver's refresh, or 24–144), bitrate,
  codec, encoder, sound, motion sharpness. Changing one while casting restarts the
  stream with it after about a second. Choices are remembered.

The top bar shows **this PC's** connection: Wi-Fi with signal bars and link rate, or Ethernet.

**Cast from the command line**

```
lowcast                      # shows the receivers on your network; type a number to cast
lowcast list                 # just print the receivers
lowcast cast --to "Living"   # pick a receiver by part of its name
lowcast cast --to 192.168.1.40           # skip discovery (when the router blocks mDNS)
lowcast cast --upscale                    # scale a smaller screen up to the receiver's size
lowcast cast --max-size 1920x1080 --bitrate 20 --fps 60 --codec hevc --monitor 1 -v
lowcast cast --no-audio                   # video only
lowcast cast --burst-frames 3             # trade some text sharpness for lower worst-case latency
lowcast cast --audio-device "Headphones"  # capture a specific output (default: the current one)
lowcast receive              # a desktop receiver for PC-to-PC casting or testing (uses ffplay)
```

Tip for TVs: switch the TV to **Game mode**. Picture processing in the TV can add 50–100 ms,
which is more than everything else in this pipeline put together.

## Choosing a receiver

In the window app, click a device in the list. On the command line, run `lowcast` and it lists every receiver on your network with its type:

```
Receivers on your network:
  1. [TV]     Living Room TV                 3840x2160 @ 60 Hz    192.168.1.40
  2. [Phone]  Pixel 8                        2400x1080 @ 120 Hz   192.168.1.52
  3. [PC]     Study PC (desktop)             1920x1080 @ 60 Hz    192.168.1.10

Cast to which one? Number [1], r = refresh, an IP address, q = quit:
```

- Type a number, or just press Enter for the first one. You can also type an IP address for a receiver that is not listed (some routers block discovery).
- **While casting, press Enter** to go back to the list and switch to another receiver; type `q` and Enter to stop.
- To skip the list (scripts, shortcuts), use `lowcast cast --to "Living Room"` or `--to 192.168.1.40`.
- To pick which of the **PC's own screens** is sent, use `--monitor 0`, `--monitor 1`, and so on.

## How the "seamless" part works

- **Discovery:** the app announces itself with mDNS/DNS-SD, the same mechanism Chromecast and AirPlay use, including whether it is a TV, phone or tablet. The PC finds it with no IP typing.
- **Auto-reconnect:** if Wi-Fi drops or the app restarts, the sender finds the same receiver by name again and resumes.
- **Takeover:** a new connection replaces the current one on the receiver, so a PC that went to sleep without closing its connection cannot block the next one.

## How resolution matching works

The receiver reports its **physical panel size** (for example 3840×2160, even when the TV's UI runs at 1080p), its refresh rate, and the **sizes and rates its hardware decoders accept** (`MediaCodecInfo.VideoCapabilities`). The sender then:

1. fits the PC screen inside the panel and keeps the aspect ratio (letterboxing, never stretching);
2. by default (**Match the receiver** in the app, `--upscale` on the command line) also scales a smaller screen *up* to the panel. **This PC's resolution** never upscales: a 1080p desktop goes to a 4K TV as 1080p and the TV enlarges it, which costs no bandwidth. Upscaling on the PC adds data but no detail; it is worth it only when the receiver's own scaler is soft. It uses bicubic filtering (shrinking uses area averaging);
3. checks the decoder limits. Many TV chips decode 4K60 only in HEVC, or decode H.264 only up to 4K30, so the sender falls back to HEVC or a lower size when needed;
4. uses the panel's refresh rate as the frame rate, or the rate you chose. A chosen rate wins over resolution: if the decoder does 4K only at 30 fps and you asked for 60, you get a smaller picture at 60 fps.

**Measured upscaling cost** (1920×1080 screen → 4096×2304 test receiver, this laptop, nothing else encoding):

| Encoder path | Where it scales | Frame rate |
|---|---|---|
| Intel Quick Sync, zero-copy | GPU (`scale_qsv`) | ~50 fps |
| NVENC (RGB copied to the CPU first) | CPU, bicubic | ~14 fps |

Automatic mode tries the GPU path first, so it gets the first row. Forcing NVENC with
upscaling to a 4K-class screen is not usable on this machine.

## Link quality: what the bars mean

The PC sends a small UDP ping to each receiver twice a second on the same port number
as the stream. UDP is used because a new TCP connection would replace a running cast.
The receiver answers with whether it is busy and its own network: Wi-Fi signal (from
RSSI: 2 × (dBm + 100)%) and link rate, or Ethernet.

- **Bars** = the worse of round-trip time (4 bars: under 6 ms; 3: under 15; 2: under 40)
  and lost replies over the last 10 s (4 bars: under 1%; 3: under 5%; 2: under 15%).
- **Network wait** (while casting) = the share of time the sender waited for the
  network to accept data. That is the real "is the link fast enough" signal. Pings
  cannot measure spare bandwidth.
- **This PC** (top bar): on Windows, Windows' own signal bars (the taskbar icon's)
  and link rate. `netsh wlan` is not used because Windows 11 blocks it unless Location
  is on. Linux reads `/proc/net/wireless`; macOS shows "unknown".
- The radio **link rate** is the most the radio could send; real throughput is
  usually half of it or less.
- Older receivers that do not answer pings show "no reply"; casting still works.

## Audio

The sender captures **whatever the PC is playing** and sends it on the same connection as the video.

- **Windows:** WASAPI loopback of the default output (or `--audio-device`). Nothing to install.
- **Linux:** the PulseAudio/PipeWire monitor of the default output (`@DEFAULT_MONITOR@`), through FFmpeg.
- **macOS:** macOS has no built-in way to capture system audio. Install [BlackHole](https://github.com/ExistentialAudio/BlackHole), add it to a Multi-Output Device so you still hear the Mac, then pass `--audio-device "BlackHole 2ch"`.

**Why uncompressed PCM:** 48 kHz stereo is 1.5 Mbit/s, about a tenth of the video. Opus or AAC would save that bandwidth but add 5–25 ms of encode and decode delay. Audio is captured in ~10 ms chunks and goes straight into a small low-latency `AudioTrack`.

**Lip sync:** audio normally arrives *before* the matching picture, because video still has to be encoded, decoded and shown. Playing audio as early as possible would therefore put the sound ahead of the lips. Every packet carries the PC's clock, so the receiver measures *when each frame actually appears* and *when each audio chunk will actually be heard* (using `AudioTimestamp`, which includes the output's own latency). It then holds audio back by exactly the difference. The two clocks never need to agree: their unknown offset cancels out in the comparison. Audio is never delayed more than the picture requires.

**Volume per device:** the window app has a volume slider and a Mute button for the device you
cast to. It is remembered for each device and changes the sound at once, without restarting
the cast. It scales the samples on the PC (100% = untouched), so the TV's own volume still
works on top of it.

What the receiver cannot see is processing *inside* a TV or soundbar. For that, press **◀ / ▶** on the remote while casting to add 0–500 ms of audio delay in 10 ms steps; the setting is remembered. The stats overlay shows how much audio is being held for sync. Bluetooth headphones on the receiver add 150–250 ms to the *audio*; that cannot be fixed by delaying audio, and delaying video to match is not implemented.

## Picture quality: what was measured and fixed

Two problems made casts look worse than they should. Both were measured, not guessed. A scrolling page of small text and coloured text was encoded at 1080p60, decoded the way a player would, and compared with the lossless original. The comparison was validated first: lossless 4:4:4 scores 64 dB.

1. **Washed-out colours (fixed).** The Intel Quick Sync GPU path encoded in "TV range" (16–235) but labelled the stream "full range". Players then stretched it wrongly: pure red came back as (237, 16, 14) and blacks turned grey. Its PSNR against a real screenshot was 22.6 dB, against 31.6 dB once fixed. Every path now converts with BT.709 limited range and labels the stream, so desktop players and Android decoders read the colours the same way. Before, many Android decoders would have guessed a different standard for HD.
2. **Soft text (fixed).** Each frame was limited to a burst of 2 frames' worth of bits. That starved the encoders:

   | 1080p60, 15 Mbit/s | text sharpness (luma PSNR) |
   |---|---|
   | Quick Sync, burst 2 frames (old) | 31.9 dB |
   | Quick Sync, burst 8 frames (new default) | 40.8 dB |
   | NVENC, burst 2 frames (old) | 35.2 dB |
   | NVENC, burst 8 frames (new default) | 39.7 dB |
   | ceiling for 4:2:0 colour (what TV/phone decoders support) | ~42 dB |

   The cost: the heaviest frame grew from 65 KB to 184 KB, which takes about 7.5 ms instead of 2.7 ms on a 200 Mbit/s Wi-Fi link. Raising the bitrate to 25–30 Mbit/s added at most about 1 dB, so the default bitrate stays. Use `--burst-frames` to choose the other side of this trade-off.

Also measured:
- **Downscaling** is the biggest blur of all: the same clip squeezed to 720p scored 18.7 dB. LowCast never shrinks below the receiver's own panel size.
- When it must shrink (a 4K PC to a 1080p TV), it uses "area" scaling. That was 3× cheaper than Lanczos on a live 4K capture, and Lanczos could not keep up with 60 fps.
- **Coloured text still has slight fringes.** TV and phone decoders only support 4:2:0, meaning colour at half resolution. That limit is the same for every casting system using H.264/HEVC hardware decoding.

## Where the latency goes, and what was done about it

"Zero latency" is not physically possible: the PC needs at least part of a frame to capture and encode it, and the TV needs at least part of a refresh to show it. The realistic goal is a few frames from the PC screen to the TV screen. The numbers below are typical figures for this kind of pipeline, not measurements from this project, except where marked.

| Stage | What this project does | Typical cost |
|---|---|---|
| Capture | Desktop Duplication (Windows), with zero-copy into NVENC/AMF/QSV when possible | ≤ 1 frame |
| Encode | GPU encoder; `zerolatency`/`ull` tuning; no B-frames, no lookahead; 8-frame VBV (see "Picture quality") | 2–8 ms |
| Framing | FLV container, so each frame is sent the moment it is done. Raw H.264 would hold every frame until the next one starts (+16.7 ms at 60 fps) | ~0 |
| Network | TCP with `TCP_NODELAY`; small send buffer, so congestion skips frames instead of queuing them; Wi-Fi low-latency lock on the receiver | 1–5 ms on 5 GHz Wi-Fi or Ethernet |
| Decode | Hardware `MediaCodec` with `KEY_LOW_LATENCY` plus vendor low-latency switches | 3–15 ms (device dependent) |
| Display | `SurfaceView` (hardware overlay); only the newest decoded frame is shown | ≤ 1 refresh + TV processing |

**Measured on the dev machine** (Windows 11, RTX 3060 laptop with Intel iGPU, FFmpeg 9.1, sender and test receiver on the same PC): from the encoder handing over a frame to the receiver reading it took **0.2–0.4 ms**. This measures only the framing and transport code, not the full screen-to-screen delay.

**Measuring the full delay yourself:** show a millisecond stopwatch on the PC (for example an online stopwatch page). Film the PC screen and the TV together with your phone's slow-motion camera, then compare the two readings across 10 or more frames. Report the median and the worst case, not the best frame. The receiver's stats overlay (press OK or tap while casting) shows fps, bitrate, decode time and skipped frames.

## Several receivers, and receivers as extra screens

**Several receivers.** Receivers that need the same picture (same screen, codec, size and
frame rate) share one capture and one encoder. A receiver that joins mid-cast gets a fresh
keyframe without interrupting the others. A slow receiver skips to the next keyframe
instead of holding everyone back. From the command line, repeat `--to`:
`lowcast cast --to "Living room TV" --to 192.168.1.40`.

Measured on the test laptop (1080p60 H.264, Quick Sync, `lowcast-bench scale`):

| receivers | one sender per receiver: fps / CPU (% of a core) / GPU 3D | shared sender: fps / CPU / GPU 3D |
|---|---|---|
| 1 | 34.6 / 9.6 / 17.9 % | 42.5 / 12.5 / 20.9 % |
| 2 | 26.8 / 12.2 / 26.4 % | 40.9 / 11.8 / 20.4 % |
| 3 | 19.0 / 16.5 / 28.9 % | 43.5 / 12.4 / 21.1 % |

The desktop was mostly static, so fps reflects screen activity as well as capacity. The
machine was also busy with builds. Read the numbers as a comparison, not absolutes.

**Extra screens (Windows).** In the app, each device can show:
- **Same as Screen N** (mirror).
- **An extra screen**: the device becomes another monitor, with a size you pick, placed
  left, right, above or below your main screen.
- **Only this device**: your PC's own screens switch off while it casts.

Extra screens use the free, signed
[Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver)
(MIT licence). Install it once, with administrator approval, from its "Driver Only" package:

```
lowcast vdd install <folder with MttVDD.inf>
lowcast vdd status
lowcast vdd set 1920x1080@60 2560x1440@60   # two virtual screens, by hand
lowcast displays                             # what --display accepts
lowcast cast --display 2 --to "Living room TV"
```

Safety: "Only this device" is never saved as your display layout. It reverts after
15 seconds unless you press Keep. It also reverts when the device disconnects, when you
stop, or when the app closes. A crash or reboot also brings your screens back. When no
device uses an extra screen, the virtual screens are taken off the desktop.

**Screen changes and running casts.** Whenever the display layout changes (a screen is
added, removed, moved or resized, by LowCast or anyone), Windows ends every running screen
capture. LowCast restarts the capture within about a second, and connected devices stay
connected. They see a short pause, not a disconnect.

**How the driver is restarted.** Without administrator rights, the driver applies a new
number of screens, or a new size, by restarting itself. Its host process crashes on purpose
and Windows starts it again ([upstream issue #351](https://github.com/VirtualDrivers/Virtual-Display-Driver/issues/351)).
Windows stops restarting a driver that crashes too often. LowCast therefore keeps the
virtual monitors it made (unused ones are only taken off the desktop) and adds the common
sizes in one go, so everyday use rarely restarts the driver. If Windows has stopped it
anyway ("Virtual Display Driver" shows an error in Device Manager), run `lowcast vdd restart`.

Windows sometimes shows a newly added set of monitors as duplicates. LowCast detects
that and gives each screen its own part of the desktop before sizing and placing it.

Why not one driver for every platform: each OS has its own display-driver model.
- Windows: IddCx (what this driver is).
- macOS: only a private API (CGVirtualDisplay).
- Linux: the compositor (GNOME/KDE virtual monitors over PipeWire) or a kernel module
  (evdi).

A custom Windows driver would only be worth it if this one were a bottleneck. It is not:
a virtual screen is captured through the same Desktop Duplication path as a real monitor
and encoded at 60 fps with no copy through the CPU (see "What was tested").

## What was tested

| Part | Status |
|---|---|
| Rust sender: 14 unit tests (FLV parsing, mode selection incl. upscaling and frame-rate priority, wire format, PCM conversion, UDP ping round trip on loopback, link bars) | pass |
| Window app on Windows: discovery list with link bars, select + Cast, live stats, Stop; driven through Windows UI Automation | pass: Quick Sync zero-copy 60 fps; ping 1–3 ms, 0% lost; this PC and the receiver both reported Wi-Fi 80% |
| Settings change while casting (codec → HEVC) restarts the stream with the new codec | verified |
| Upscaling 1920×1080 → 4096×2304 | output size and BT.709 tags verified with ffprobe; speed in the table above |
| Windows audio loopback → desktop receiver | pass: 48 kHz stereo at 1.53 Mbit/s alongside 60 fps video; signal checked for corruption (sample-to-sample correlation 0.995, left/right 1.00) |
| Windows, end to end with mDNS discovery → desktop receiver | pass: 1080p60 H.264 and HEVC; downscale to 720p; NVENC, Quick Sync (zero-copy and copy), AMF not available, x264 CPU fallback |
| Hybrid laptop: NVENC zero-copy fails (the screen is on the Intel GPU), falls back automatically | verified |
| Receiver picker: two receivers listed with type, pick by number, Enter-to-switch mid-cast, q to quit | verified (scripted input) |
| Colour accuracy per encoder path, text sharpness per setting | measured, see "Picture quality" |
| macOS / Linux capture command lines | written from FFmpeg docs, **not run** |
| Android receiver on a Sony BRAVIA VU31 (Android 14), installed over network ADB | **pass:** compiled first time; discovered as `[TV] 3840x2160 @ 60 Hz` (real panel size, although Android's UI runs at 1080p); 1080p60 H.264 casting with PC sound, picture confirmed on the TV by the user; ping 16 ms, 0% lost; TV reported its Wi-Fi as 76% (−62 dBm), 144 Mbit/s link |
| Same TV with "Match the receiver" (1080p screen upscaled to 4K) | works but only **24 fps**: 4K60 needs HEVC on this TV, Quick Sync's HEVC path failed on this laptop, and NVENC then scales on the CPU. Use "This PC's resolution" and let the TV scale |
| Window app on macOS / Linux | **not run**; Linux network info is untested |
| Shared encoding (`tests/share_live.rs`, real sessions to in-process receivers) | pass: 2 receivers on 1 encoder; late joiner gets a keyframe, the first receiver's largest gap 76 ms; receivers wanting H.264 and HEVC get separate encoders |
| `lowcast-bench selftest` (the measuring tool checked against known input) and `run`/`scale` hard checks (handshake, parameter sets, SPS size = Start size, keyframes, no stall > 1 s, sender exits and leaves no FFmpeg behind) | pass |
| Capturing a chosen display on any GPU (`--display`) | pass on the built-in display (Intel GPU, Quick Sync zero-copy) |
| Virtual Display Driver 26.12.3 control (`vdd_live` tests): install, settings, 2 monitors and back | pass |
| A screen added and removed while another screen is cast (`tests/extend_live.rs`) | pass: the cast keeps running (before the fix, FFmpeg's capture ended with DXGI_ERROR_ACCESS_LOST and the receiver was disconnected) |
| A new extra screen is ready and casting on the first attempt | pass: ready in 1.6 s, 3 rounds (before the fix: 15.8 s, waiting for Windows to switch the screen on by itself) |
| Extra screens (`tests/extend_live.rs`): two receivers become 1280×720 and 1920×1080 screens in a row right of the main one; each captured at its own size; resizing one restarts only that one; afterwards the PC's layout is exactly as before | pass |
| "Only this device": the PC's screen switches off, the virtual one becomes main and is captured, it reverts by itself after 15 s without Keep | pass |
| Casting a virtual screen, 1080p60 with motion (`lowcast-bench`) | pass: 60 fps, NVENC zero-copy (the virtual screen renders on the RTX 3060), about 6% of one core; 3 receivers sharing it: 60 fps each, same GPU load |
| Idle virtual screen with `--skip-static` | 41 frames in 4 s instead of 208 |

## Known limitations

- No remote input (mouse/keyboard from the TV) yet.
- **Testing on one PC with audio:** if the sender and `lowcast receive` run on the same PC, the receiver's sound is captured again and echoes. Use `lowcast receive --no-audio` there.
- PC and receiver sound cards run on separate crystals (~0.01% apart). Over long sessions the receiver drops a 10 ms chunk now and then, or plays a tiny gap, to stay in sync.
- **No authentication or encryption.** Anyone on the same network can cast to an open receiver and see the stream. Use it on networks you trust. Adding a pairing PIN is the obvious next step.
- **The app must be open** on the receiver. Waking the TV automatically would need a foreground service and the overlay permission.
- **TCP on bad Wi-Fi:** one lost packet delays the frames behind it (head-of-line blocking). Moonlight uses UDP with forward error correction instead; that is the upgrade path if you see stutter on a busy network.
- **Linux Wayland:** `x11grab` cannot see native Wayland windows. The sender tries `kmsgrab`, which needs `sudo setcap cap_sys_admin+ep $(which ffmpeg)`. A PipeWire portal capture would be the proper fix.
- **macOS** asks for Screen Recording permission for your terminal on first run.
- Some older decoders hold 1–2 frames unless the SPS signals `max_dec_frame_buffering`. If the decode time on the stats overlay is above ~30 ms, this is the likely cause.
- Windows paths longer than 260 characters break Rust builds; build from a short folder such as `C:\src\lowcast`.
- **This PC's network** is read from the connection Windows uses for the internet. On a PC with both Ethernet and Wi-Fi, the path to the receiver could use the other one.
- The window app keeps the receiver list live, but a receiver that vanishes without saying goodbye stays listed until its mDNS record expires. Its bars show "no reply" in the meantime.
- **Building the Android app on Windows:** Gradle fails in deeply nested folders (260-character path limit). Build from a short path such as `C:\Users\<you>\Android\src\lowcast-android`.
- **Some TVs never show the "Allow USB debugging?" prompt** at first. On the BRAVIA, revoking the debugging authorisations and switching USB debugging off and on made it appear.
- **Shrinking a 4K screen runs on the CPU** (about 3.5 cores at 60 fps on the test laptop): FFmpeg's GPU scaler (`scale_d3d11`) rejected the captured textures. Casting a 4K PC to a 4K TV needs no shrinking and stays on the GPU.

## Alternatives you should compare against

- **Sunshine (PC) + Moonlight (Android/TV):** a mature open-source project with the same architecture plus UDP/FEC, audio, input and pairing. If you only need the result rather than building it, use that. It is also the right baseline to measure LowCast against.
- **Miracast / Chromecast tab casting:** built in, but typically 100–300 ms and they do not match resolution.

## Layout

```
sender/src/app.rs         window app (egui): devices + link bars, settings, live stats
sender/src/app_theme.rs   window app look: colours, flat style, app icon (drawn in code)
packaging/windows/install.ps1  per-user install with Start menu and desktop shortcuts
sender/src/main.rs        command line: receiver picker, cast loop with reconnect
sender/src/engine.rs      one cast session (shared by both front ends)
sender/src/share.rs       one capture + encode shared by receivers that want the same stream
sender/src/displays.rs    Windows displays: list, modes, arrange, temporary layouts, capture target
sender/src/vdd.rs         Virtual Display Driver: install, settings, virtual monitors (Windows)
sender/src/extend.rs      receivers as extra screens: create, size, place, "only this device"
sender/src/bench.rs       lowcast-bench: fake receivers with hard checks, CPU/GPU load, scaling
sender/src/link.rs        UDP link check: pinger and responder (unit tested)
sender/src/netinfo.rs     this computer's Wi-Fi signal / Ethernet
sender/src/plan.rs        resolution / codec / bitrate selection (unit tested)
sender/src/capture.rs     FFmpeg pipeline candidates per OS and GPU, with fallback
sender/src/flv.rs         FLV → Annex-B frames (unit tested)
sender/src/protocol.rs    wire format (unit tested)
sender/src/audio.rs       system-audio capture to PCM (unit tested)
sender/src/discovery.rs   mDNS browse, live watcher, advertise
sender/src/receiver.rs    desktop receiver for testing
android/app/src/main/java/dev/lowcast/receiver/
    MainActivity.kt       fullscreen UI, letterboxing, stats overlay, Wi-Fi lock
    StreamServer.kt       TCP server and protocol
    VideoDecoder.kt       low-latency MediaCodec decode + newest-frame rendering
    AudioPlayer.kt        low-latency AudioTrack playback + A/V sync
    Capabilities.kt       panel size and decoder limits
    NsdAdvertiser.kt      mDNS announcement
    LinkResponder.kt      answers link-check pings with Wi-Fi/Ethernet status
```
