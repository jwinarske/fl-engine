# fl-engine

[![CI](https://github.com/jwinarske/fl-engine/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/jwinarske/fl-engine/actions/workflows/ci.yml)
[![License: BSD-3-Clause](https://img.shields.io/badge/license-BSD--3--Clause-blue)](LICENSE)
[![MSRV 1.94.1](https://img.shields.io/badge/MSRV-1.94.1-orange)](rust-toolchain.toml)

A Flutter engine in Rust, for embedded Linux. It runs the `libapp.so` the Flutter tooling builds, on a board with no display server, and draws dart:ui through [emblema](https://github.com/jwinarske/emblema), a Rust renderer for Vulkan and GLES.

![blend_modes: the stock engine's frame, fl-engine's, and the difference](docs/images/compare-blend_modes.png)

20 of the apps here are checked against the stock engine: flutter_tester with Impeller renders the golden, fl-engine renders the same app at the same size, and CI compares the two frames pixel by pixel.

## What runs

* [Wonderous](https://github.com/gskinnerTeam/flutter-wonderous-app): every screen but its videos, and on a Raspberry Pi 4's touch panel over KMS ([docs/wonderous.md](docs/wonderous.md))
* Those 20 apps: shapes, paths and path ops, text, images, gradients, the blend modes, color and image filters, shadows, masks and meshes, textures, fragment shaders and the images they sample, fragment shaders as image filters, matrix image filters, Material, and input
* Input: keys, text input, mouse, touch, touchpad and scrolling, from the seat's devices or a script
* Dart: AOT and JIT, dart:io (HTTPS included), isolates, FFI both directions, Dart plugins and the desktop texture registrar
* x86_64, aarch64 and riscv64. Boards: Raspberry Pi 4 and 5, VisionFive 2

## Numbers

| | |
|---|---|
| `fl-dart`, release, x86_64 | 10.4 MB; 7.35 MB without TLS, the image decoders and ICU's dictionaries |
| On the target | No C++ runtime: the Dart VM, ICU, BoringSSL and libc++ are linked in |
| Display | No display server: KMS, with seatd or a console login. Or a window on a Wayland compositor |
| First frame, Pi 5, empty shader caches | 272 ms; 9.3 ms after `fl-dart prepare`; 6.0 ms after `fl-dart prepare --assets` |
| First frame, Pi 4, the same | 1.1 s; 37 ms after `fl-dart prepare`; 24 ms after `fl-dart prepare --assets` |

The first-frame rows are `apps/fragment_shader` at 1600x1200, DPR 2, with Mesa's and fl-engine's caches emptied before each run.

A 3D app's Flutter GPU pipelines are prepared from a list of them, which a run of the app writes, on a board or on a workstation:

```console
$ fl-dart run-app app.so --record-gpu-pipelines pipelines.txt
$ fl-dart prepare --assets app.assets --gpu-pipelines pipelines.txt
```

The list has the pipelines that run drew with; another run with the same file adds its own. It is for one build of the app's shaders. On a Pi 5, flutter_scene's Dice Shadows shows its 3D only 4.5 minutes into its first run, when the driver has compiled two shaders; the rest of the app is drawn meanwhile. After a `prepare` there, from a list written on a workstation, its longest stop was 1.1 s. The `prepare` itself took five minutes, for the 35 pipelines of three examples. It helps where the driver keeps what it compiles, as Mesa's do.

## On a Wayland compositor

`fl-dart`, built with `--features window`, shows an app in a window:

```console
$ fl-dart run-app app.so 1280x720 --window
$ fl-dart run-app app.so --window --fullscreen --output HDMI-A-1
$ fl-dart run-app app.so --window --shell agl --activation-area 0,80,1920x900
$ fl-dart run-app app.so 1920x80 --window --shell-role panel-top
$ fl-dart run-app app.so --window --ivi-surface 10
```

| `--shell` | Protocol | Where |
|---|---|---|
| `xdg` | `xdg_wm_base` | desktops, kiosks, and an AGL application's window |
| `agl` | `agl_shell` | Automotive Grade Linux: an output's background, or a panel |
| `ivi` | `ivi_application` | Weston's ivi-shell, with the surface's ID |
| `simple` | `wl_simple_shell` | RDK, on Westeros |
| `auto` | | the default: the one that fits the compositor and the other options |

The window's mouse, touchpad, touch screen and keyboard are the app's input, unless `--input` gives a script's. Its keys are the compositor's keymap's, read with the system's libxkbcommon, and dead keys and compose sequences are those of the user's `~/.XCompose`, or of the locale, `--compose`'s if given. Input methods and on-screen keyboards are the compositor's, through its text input protocol, v3 or v1.

## On a Pi 5

`apps/filter_showcase`: four fragment shaders as `ImageFilter.shader`, animated over one scene, on a Raspberry Pi 5's HDMI display over KMS (v3dv), captured by `fl-dart run-app --kms --capture`.

![filter_showcase on a Raspberry Pi 5](docs/images/filter-showcase-pi5.png)

## Against the stock engine

Left, the stock engine's golden; middle, fl-engine's frame; right, every pixel that differs, in red as bright as the difference, over the golden faded. Drawn by `tools/readme-images/compose.py` from the app lane's frames on lavapipe.

![gradients](docs/images/compare-gradients.png)

![fragment_shader](docs/images/compare-fragment_shader.png)

![text](docs/images/compare-text.png)

## Not yet

* In a Wayland window: a stylus
* X11, on purpose
* Platform views, and so Wonderous's videos, which need a web view
* `ImageFilter.shader` composed after another filter, which Impeller re-rasterizes; `ImageFilter.matrix` inside a composition, and at `FilterQuality.none`, drawn linear; `Isolate.spawnUri`
* On purpose: an `ImageFilter.shader` layer under `Opacity` is drawn at that opacity, where Impeller drops it
* A published release

Status: milestones 1 to 4 done (the VM, dart:ui, images and text, input and KMS); now Wonderous and the rest of dart:ui. [CHANGELOG.md](CHANGELOG.md) has what landed since.

## Build

Toolchain is pinned in `rust-toolchain.toml` (1.94.1, Yocto wrynose). MSRV 1.94.1, drmkit's.

Fetching needs no token. If `GITHUB_TOKEN` (or `GH_TOKEN`) is set it is sent, which raises the GitHub API rate limit:

    cargo xtask fetch-prebuilt --target x86_64-unknown-linux-gnu --mode aot
    cargo build -p fl-dart-cli

Without `--target` the host's own is fetched: on Apple silicon `aarch64-apple-darwin`, aot and aot-nossl. There is none for an Intel Mac.

JIT (x86_64 Linux dev hosts only):

    cargo xtask fetch-prebuilt --target x86_64-unknown-linux-gnu --mode jit
    cargo build -p fl-dart-cli --no-default-features --features jit

A release build, as the board kit's, is built for size (link-time optimized, `opt-level = "s"`, stripped): `fl-dart` is 10.4 MB on x86_64, 10.8 MB with `kms`:

    cargo build --release -p fl-dart-cli

The JPEG, GIF and WebP decoders are the features `jpeg`, `gif` and `webp`, on by default; PNG is always read. A build names the ones its images need, and an image in a format left out is refused by name, an exception in the app. With none, 0.5 MB less (JPEG 309 kB with its SIMD code, GIF 37 kB, WebP 149 kB). `jpeg` alone is the decoder without SIMD, and `jpeg-simd` the one with it:

    cargo build --release -p fl-dart-cli --no-default-features --features aot,jpeg-simd

Images are decoded off the UI thread by half the CPUs, from one thread to four; `--decode-threads N` sets it, from 1 to 8, and an embedder calls `fl_ui::set_decode_threads` before the first image. Each decode in flight holds its image whole, so the count bounds the memory a page's images take while they load: one is the least. An image of more than 8 megapixels is decoded with no other in flight, so the threads together take no more than one such image may. An animation's frames are decoded by one thread whatever the count.

When memory runs short a run lets go of what it can make again. On Linux it listens for the kernel's pressure stall information: a trigger on its own cgroup's `memory.pressure`, which says how its own tasks stall whether the limit they meet is the unit's (`MemoryHigh`) or the board's, and where that cannot be opened, on `/proc/pressure/memory`. When the kernel reports, the Dart VM frees what it keeps for reuse and each isolate collects its garbage; the framework is told on `flutter/system`, which empties its image cache and calls the app's `didHaveMemoryPressure`; the runs of text shaped so far are forgotten; and the raster thread keeps only the glyphs the last frame drew, forgets the fills it kept and gives back its upload buffers and those a frame is multisampled and clipped in. The frame on the screen stays, and what went is made again as it is drawn, so reports are acted on no more often than every ten seconds. `FL_MEMORY_PRESSURE` sets the trigger as the kernel reads it (`some 150000 2000000`, tasks stalled for 150 ms of two seconds, if not set), or `off` for none. A kernel built without pressure information, one started with `psi=0` (Raspberry Pi OS, unless `psi=1` is on its command line), and an older one that lets only a privileged process set a trigger, are listened to by nothing. `--low-memory N` says memory is short once N frames are drawn, to see what an app does when told, and `--times` counts the times (`trims=`). An embedder says so itself, with `fl_shell::Wake::low_memory` and `fl_raster::RasterThread::trimmer`: Android's `onTrimMemory` is the place.

`--old-gen-mib N` limits the Dart heap's old generation to N MiB. Past it an allocation is an `OutOfMemoryError`, which an app may catch and answer by letting go of something; with no limit the heap grows until the system has no more, and on a board that is the kernel choosing a process to kill. The error comes for the allocation that would pass the limit, a large one most usefully: a heap filled to the limit in small pieces leaves the VM no room of its own, and it ends the run (`Out of memory`) instead.

`jpeg-simd`, on by default, is the JPEG decoder's SIMD code: a photo of 1800 by 2064 decodes in 6 to 16 ms with it and 23 to 32 without on an x86_64 desktop, and in 25 to 45 and 71 to 94 on a Raspberry Pi 5. The pixels are the same. It is AVX2 on x86, used where the CPU has it, and NEON on arm64; other CPUs gain nothing. It is unsafe code, in a decoder that may be given images from a network: a build that leaves it out has that crate with unsafe code forbidden:

    cargo build --release -p fl-dart-cli --no-default-features --features aot,jpeg,gif,webp,dictionary

`dictionary`, on by default, is ICU's dictionaries for Thai, Lao, Khmer and Burmese, 1.1 MB: without it a run of one of those scripts is one word and wraps only at a space, and every other script is as it was. With the decoders and it left out, 8.97 MB.

`no-secure-sockets` links a VM whose dart:io has no secure sockets, and so no BoringSSL: 8.75 MB where the default is 10.37, 7.35 MB with the decoders and the dictionaries left out too. `SecureSocket` and HTTPS from dart:io then throw `ArgumentError`, so it is for a product that makes no TLS connection from Dart (third_party/dart-prebuilt/README.md):

    cargo xtask fetch-prebuilt --mode aot-nossl
    cargo build --release -p fl-dart-cli --features no-secure-sockets

Without a VM (lint, docs, compile-fail tests):

    FL_DART_SDK_OUT=none cargo clippy --workspace --all-targets
    FL_DART_SDK_OUT=none cargo test -p fl-dart-vm --features aot --lib --test compile_fail

The compile-fail tests compare rustc's whole output, which includes lines of the standard library's source, so they need the pinned toolchain with its `rust-src` component. rustup installs both from `rust-toolchain.toml`; a toolchain from elsewhere needs the component added, and the expected output is only to be rewritten (`TRYBUILD=overwrite`) with it present.

## Run

Use the Dart SDK at the pinned version. `fl-dart` is `target/debug/fl-dart`. The AOT and JIT builds write the same binary, so rebuild when switching.

    dart compile aot-snapshot hello.dart -o hello.aot
    fl-dart run-aot hello.aot

JIT build:

    dart compile kernel hello.dart -o hello.dill
    fl-dart run hello.dill

libapp.so from `flutter build linux --release`, using the Flutter release that pins the same Dart revision:

    fl-dart run-aot build/linux/x64/release/bundle/lib/libapp.so

Flutter app, through dart:ui. Built with the pinned Flutter release's compilers; one line per frame:

    tools/flutter-app/build.sh /path/to/flutter apps/colored_box out
    fl-dart run-app out/colored_box.so 800x600@2

An app's shaders are compiled by fl-shader, not the engine's `impellerc`.
`build.sh` builds it for the host and builds the app in a copy of the
Flutter release given, `target/sdk/<key>/sdk`, its files hard links to the
release's: fl-shader goes where the flutter tool runs `impellerc` from in
the copy (`bin/cache/artifacts/engine/linux-x64/impellerc`), the stock one
kept beside it as `impellerc.stock`. The release given is not changed,
past its flutter tool brought up to date as any of its commands would, and
a stock `flutter build` from it compiles with its own `impellerc`. Its
artifacts must be its engine's: `build.sh` says the `flutter precache` to
run if not. A new
copy is made when the release or its cache changes, after a `flutter
precache`, which is best not run while builds are: it rewrites files the
copies share. Old copies can be removed; an app built in one names it in
its package config until its next `pub get`. An app built by the stock tool and
then by `build.sh` has its build caches made again, its build hooks' shader
bundles among them; the stock tool does not know to, so `flutter clean` an
app `build.sh` built before a stock build of it.
`FL_SHADER=/path/to/fl-shader` takes one built elsewhere. It compiles a
Flutter GPU shader bundle too, which a build hook asks for (`impellerc
--shader-bundle`, as `flutter_gpu_shaders` and flutter_scene run it): each
vertex and fragment shader's Vulkan stage, with impellerc's reflection.

An app in a pub workspace, as flutter_scene's examples are, builds the same
way from its own directory: `build.sh` reads the workspace's package config.
`apps/gpu_hooked` is one, its member's shader bundle made by a
`flutter_gpu_shaders` build hook.

`build.sh` also lays the app out as `flutter build linux` lays out a bundle,
`out/colored_box/` with `lib/libapp.so` and `data/flutter_assets` (and the
pubspec's `version.json`), and `run-app` takes the directory as well. A
plugin that looks beside the running executable, as `package_info_plus` does
for the version, finds the app's own files when `fl-dart` is copied into the
bundle and run from there:

    cp fl-dart out/colored_box/ && out/colored_box/fl-dart run-app out/colored_box

On a Mac, `bundle-macos` makes an app bundle that opens from the Finder, with the Vulkan loader and KosmicKrisp in it, so that a Mac with no Vulkan SDK runs it (macOS 26 on, Apple silicon). `VULKAN_SDK` names the SDK the two are taken from:

    cargo build --release -p fl-dart-cli --features window
    cargo xtask bundle-macos out/colored_box "out/Colored Box.app" --id org.example.colored-box

`--icon` takes an `.icns` file and `--program` another `fl-dart`. The version is the pubspec's. The signature is ad hoc, which is for the Mac it was made on: an app others download needs a Developer ID (`--sign "Developer ID Application: ..."`, with `--entitlements` if it needs any), which signs everything in the bundle for the hardened runtime, and then Apple's notarization. That has not been tried here with a real identity. The loader's and KosmicKrisp's licenses go into the bundle; `xtask/assets/macos-bundle/README.md` says what to check before shipping them. Opened with no arguments, the program runs the bundle's app in a window; given arguments it is `fl-dart`, and `run-app` takes the `.app` too.

Drawn by emblema offscreen (Vulkan; Mesa's lavapipe works) and written as a PNG:

    fl-dart run-app out/colored_box.so 800x600@2 --png frame.png

Drawn to a display with no compositor (KMS, on a board), at the display's mode and rate. Built with `--features kms`; needs a seat (seatd, or a login on the console), libseat, libinput and libudev. The seat's keyboards, mice and touch screens are its input, and a mouse's pointer is drawn from the machine's cursor theme:

    fl-dart run-app out/counter.so @2 --kms

With `--capture shot.png`, Print Screen writes what the display shows, the cursor with it, to a PNG (`shot.png`, then `shot-2.png`):

    fl-dart run-app out/cursors.so --kms --capture shot.png

Or to a display a Wayland compositor leases out (`wp_drm_lease_device_v1`), beside the compositor's own: an instrument cluster's, say. Built with `--features kms,window`, and needs no seat. `--connector` names the display where several are offered. A display the compositor takes back, as it may when it is switched away from, is drawn to again once it is to be had. The compositor keeps the keyboards, mice and touch screens, so the app has no input but a script's:

    fl-dart run-app out/counter.so --kms --lease --connector HDMI-A-2

Sway and others on wlroots lease out only a display that says it is not for a desktop, as a headset does; GNOME also one its monitor configuration sets aside for it. Weston and AGL's compositor lease none.

AGL has a daemon for it instead, `drm-lease-manager`, which holds the card and divides its displays among whoever asks, by the names in its configuration. Built with `--features kms`:

    fl-dart run-app out/counter.so --kms --lease-manager cluster

Where a lease has several displays, `--connector` names one. A run ends when the manager gives its lease to another client, as it does if started with `--lease-transfer`, for that one to take over: the last frame stays up until the other draws. It ends as a failure, so a service that restarts on failure would take the lease back. `DLM_RUNTIME_PATH` is where the manager's sockets are, if not `/var/run/drm-lease-manager`.

With `--times`, a run ends by saying where its frames' time went: the UI thread's builds, and the raster thread's stages (the scene recorded, the wait for a buffer, the frame handed to the GPU, the frame committed or read back), each the median and the longest of the last 256 frames, in microseconds. A display's frame is not waited for: its fence goes with the commit for the kernel to wait on, and `fence_waits` counts the commits that took none, the thread waiting in the kernel's place. The first, which sets the mode, is always one. `pipelines=kept` says the pipelines a run before compiled were taken from `fl-engine/pipelines` under `$XDG_CACHE_HOME` (or `~/.cache`; on macOS `~/Library/Caches`, on Windows `%LOCALAPPDATA%`), where `--kms`, `--window` and `fl-dart prepare` keep them for a driver that keeps none itself; `new` that there were none to take. `unchanged` counts the frames that were not drawn, a window or a display still showing the same picture, which stands for a second at the most; `FL_RASTER_DRAW_ALL=1` draws them all. A display's frame may have only what changed drawn, over the picture its buffer still holds, where that is a quarter of the screen or less and nothing in the scene filters what is under it, and `repainted` counts those; a Wayland window's frames are drawn so too, and another window's with `FL_RASTER_REPAINT=1`; `FL_RASTER_REPAINT=0` draws each whole, and `FL_RASTER_CHECK_DAMAGE=1` also draws each of them whole and compares the two, which is slow, and `repainted_wrong` counts the ones that differ by more than their rounding, which a gradient in a layer moved by a matrix filter may, being dithered otherwise there:

    fl-dart run-app out/counter.so --kms --frames 600 --times

A run off screen prints a line for each frame, with its size and how many layers, pictures and draws it has. On a display or in a window `--frame-lines` asks for them.

A last line, `fills:`, is of the filled paths whose triangles are kept from frame to frame, so that one that does not change is not triangulated again in each: how many were answered from what is kept (`hits`), how many were not and were made (`misses`), how many were discarded for room (`evictions`), and what is kept at the end. Paths of a few points and strokes are not looked for, and are in none of them.

A frame's antialiased edges are drawn at four samples, and at one on Mesa's
`pvr` driver (a BeaglePlay's), whose multisampled passes read back empty; a
line on standard error says so. `FL_CANVAS_SAMPLES` sets how many, 1, 2, 4, 8
or 16, on any driver; where the device has not that many, the most it has
below it. `FL_CANVAS_SAMPLES=1` draws without multisampling, for another driver
whose multisampled passes go wrong or a GPU too small for the frames at four:

    FL_CANVAS_SAMPLES=1 fl-dart run-app out/counter.so --kms

`FL_RASTER_QUEUE=1` lets a frame wait in line for the display behind the one
that is about to be shown, so the GPU goes on with the next instead of idling
until the flip. An app that just misses the display's rate draws more frames:
about 8% more on a Raspberry Pi 4. Each frame is shown a refresh later, or two
where the GPU is already busy all the time, and then for nothing gained, so it
is off unless asked for. It is for `--kms` only, and takes one more buffer of
the display's size:

    FL_RASTER_QUEUE=1 fl-dart run-app out/counter.so --kms

An application's Flutter GPU buffers may hold a quarter of the GPU's largest
heap of its own memory at once, and never less than 256 MiB; past that, the
buffer is refused with a Dart error. On a board whose GPU shares the system's
memory that heap is the RAM the GPU may use, a quarter to half of it on the
boards measured. `FL_GPU_BUFFER_MIB` sets the budget in
MiB instead, for a board that must keep Flutter GPU to less:

    FL_GPU_BUFFER_MIB=128 fl-dart run-app out/scene.so --kms

Its textures have a budget of their own, a quarter of the same heap and never
less than 512 MiB, which `FL_GPU_TEXTURE_MIB` sets in the same way.

On a device without `VK_EXT_pipeline_robustness`, which does not bound what an
indexed draw reads of its vertex buffers, each indexed draw's largest index is
checked when its command buffer is submitted, and the submit is refused with a
Dart error if it is past a vertex buffer, or if the index data was never
written or is filled by a copy from a texture. `FL_GPU_CHECK_INDICES=1` asks for
the same check on a device that bounds the reads itself.

A draw that writes stencil through a write mask the device does not honor is
refused with a Dart error. Which devices do not is known by name, and
emblema measures a format at the first such draw into it, inside a frame.
`FL_GPU_MEASURE_STENCIL=1` measures each depth and stencil format while the
application starts instead: 76 ms on a Raspberry Pi 5, 125 ms on an i.MX 8M
Plus.

Notes:

* A snapshot from another SDK is refused, with both versions named
* Opening a snapshot runs its code. Only open snapshots you would run as a binary

## Test

    FL_DART_SDK_BIN=/path/to/dart-sdk/bin/dart cargo test -p fl-dart-cli

Covers hello world, run loop (microtasks, timers, futures), uncaught exception with Dart stack trace, FFI both directions, snapshot version mismatch. CI runs AOT and JIT on x86_64, and AOT on aarch64 and riscv64 under qemu, on every push to main.

Soak, release build. 1,000 isolate cycles per program, 100 VM lifecycles, valgrind (AOT, needs `valgrind`):

    FL_DART_SDK_BIN=/path/to/dart-sdk/bin/dart cargo test --release -p fl-dart-cli --test soak -- --ignored

Sanitizers, x86_64 JIT, pinned nightly (see `.github/workflows/sanitize.yml`):

    cargo xtask fetch-prebuilt --mode jit-tsan
    FL_DART_SDK_BIN=/path/to/dart-sdk/bin/dart RUSTFLAGS=-Zsanitizer=thread \
      cargo +nightly-2026-10-13 test -Zbuild-std \
      --target x86_64-unknown-linux-gnu -p fl-dart-cli --no-default-features --features jit

`-Zsanitizer=address` with `jit-asan` for ASan.

Cross, under qemu (see `.github/workflows/cross.yml`):

    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER="qemu-aarch64 -L /usr/aarch64-linux-gnu" \
    FL_DART_TEST_RUNNER="qemu-aarch64 -L /usr/aarch64-linux-gnu" \
    FL_DART_SDK_BIN=/path/to/dart-sdk/bin/dart \
    cargo test -p fl-dart-cli --target aarch64-unknown-linux-gnu

## Board run

Exit criterion 2 on Raspberry Pi 5 and VisionFive 2. The cross lane builds a kit per target and keeps it 90 days (artifact `fl-dart-board-kit-<target>`), or build it:

    tools/board-kit/build.sh aarch64-unknown-linux-gnu /path/to/dart-sdk/bin/dart kit [/path/to/flutter]

With the pinned Flutter release named, the kit has the display's check too: `fl-dart-kms` (fl-dart with `--features kms`, linking the target's libseat, libinput, libudev and libxkbcommon through pkg-config) and the apps it shows.

A fifth argument, `nossl`, builds the kit on the VM without dart:io's secure sockets (`--features no-secure-sockets`; `cargo xtask fetch-prebuilt --target <target> --mode aot-nossl` first). The cross lane keeps that one too, `fl-dart-board-kit-<target>-nossl`.

On the board:

    tar xJf fl-dart-board-kit-aarch64-unknown-linux-gnu.tar.xz
    cd fl-dart-board-kit-aarch64-unknown-linux-gnu
    ./run.sh | tee report.txt
    ./run.sh --input | tee report.txt    # with someone at the board
    ./run.sh --mode 1280x720             # the display at one of its other modes

* One PASS/FAIL line per check: criteria 2-6. Exit 0 only if all pass
* The display: 300 frames of an app on KMS, none dropped and no blank missed. It needs a seat (seatd, or a login on the console) and no compositor on the card; a board with no display or no seat is a SKIP, said and counted
* `--input`: a key pressed, and a click or a touch, each within 20 seconds, reach the framework
* POSIX sh; `fl-dart` depends on nothing else on the board, `fl-dart-kms` on the four libraries
* MANIFEST holds the commit and every file's sha256
* Under qemu (FL_DART_TEST_RUNNER) RSS is reported, not asserted: qemu-user keeps about 39 kB per guest thread

## Crates

* fl-dart-sys - bindings to the Dart embedding API, links a prebuilt VM
* fl-dart-vm - safe layer: Vm, Isolate, scopes, handles, ports, snapshots
* fl-dart-ffi - native binding layer: symbol tables, peers on native-field wrappers
* fl-ui - dart:ui natives
* fl-shell - embedder: views and the runtime hooks a framework isolate needs
* fl-input - the input boundary: events as data, what a source delivers them through, and the Linux embedder's pointer managers, key path and text input, with the platform's input method and clipboard behind traits
* fl-input-script - scripted input source, for CI and tests
* fl-platform-kms - the KMS platform through drmkit: the seat, the display as emblema's scanout output, the card's or one leased from a compositor or from AGL's lease manager, the seat's input devices, the mouse cursor on the card's cursor plane, its XKB keymap and its compose tables for dead keys (links libseat, libinput, libudev and libxkbcommon)
* fl-platform-wayland - a window on a Wayland compositor, shown through xdg-shell, AGL's shell, ivi-shell or RDK's simple shell, its mouse, touchpad, touch screen and keyboard, and the mouse's cursor; and a display leased from the compositor (loads the system's libwayland-client when a window is opened, and its libxkbcommon when there is a keyboard)
* fl-raster - dart:ui scenes drawn by emblema
* fl-dart-cli - `fl-dart` binary
* fl-shader - Flutter's shaders compiled as the engine's `impellerc` compiles them, in Rust on naga: a fragment shader to the IPLR runtime stage a `FragmentProgram` loads, and a Flutter GPU shader bundle, both the Vulkan stage fl-engine reads. Its uniform tables match impellerc's over Flutter's own FragmentProgram fixtures (`crates/fl-shader/tests/corpus`), and its bundles' reflection impellerc's over fl-engine's fixture bundles and flutter_scene's shaders (`crates/fl-shader/tests/bundles`); `tools/flutter-app/build.sh` installs it as the Flutter release's `impellerc`
* xtask - `cargo xtask bindgen`, `cargo xtask fetch-prebuilt`, `cargo xtask bundle-macos`

Isolate thread affinity, enter/exit pairing and handle lifetime are compile errors when misused. See `crates/fl-dart-vm/tests/compile_fail`.

## Dart VM

Built from dart-lang/sdk at a pinned revision, consumed as a prebuilt static archive. Cargo does not build C++.

* Pin: Dart 3.14.2 (`00891b1a`), the `dart_revision` in Flutter stable's engine DEPS
* Targets: x86_64 (jit, aot, jit-asan, jit-tsan), aarch64 (aot), riscv64 (aot); `aot-nossl` for each, `aot` with dart:io built without secure sockets
* One archive per target/mode: VM, dart:io embedder, ICU, zlib, BoringSSL, libc++. No C++ runtime needed on target
* Built by `.github/workflows/dart-prebuilt.yml` (`tools/dart-prebuilt/build.sh`), published as a release
* Downloads are checked against `third_party/dart-prebuilt/<version>/SHA256SUMS`

## Docs

* [docs/m1-fl-dart-vm.md](docs/m1-fl-dart-vm.md) - milestone 1 brief
* [docs/m2-dart-ui.md](docs/m2-dart-ui.md) - milestone 2 brief: dart:ui, first frame through emblema
* [docs/m2-status.md](docs/m2-status.md) - milestone 2 progress and findings
* [docs/m3-images-text.md](docs/m3-images-text.md) - milestone 3 brief: images and text
* [docs/m3-status.md](docs/m3-status.md) - milestone 3 progress and findings
* [docs/m3-exit.md](docs/m3-exit.md) - milestone 3 exit criteria and their evidence
* [docs/m4-input.md](docs/m4-input.md) - milestone 4 brief: input, and KMS on the boards
* [docs/m4-status.md](docs/m4-status.md) - milestone 4 progress and findings
* [docs/m4-exit.md](docs/m4-exit.md) - milestone 4 exit criteria and their evidence
* [docs/wonderous.md](docs/wonderous.md) - running Wonderous: what stopped it, and what is next
* [docs/ihs-plugins.md](docs/ihs-plugins.md) - design draft, not agreed: hosting ivi-homescreen's plugins (nav_map, ihs_wl_server and others)
* [docs/m1-exit.md](docs/m1-exit.md) - milestone 1 exit criteria and their evidence
* [docs/m1-status.md](docs/m1-status.md) - decisions and findings since the brief. Newer where they disagree
* [docs/m1-s15-findings.md](docs/m1-s15-findings.md) - open embedding questions, answered from Dart and Flutter source

## License

BSD-3-Clause, see [LICENSE](LICENSE)

Some of fl-engine is ported or copied from other projects, and that code
stays under its project's license. Each such source file names
what it derives from at its top, and the licenses are in
[LICENSES](LICENSES):

| Upstream | Copyright | What in fl-engine | License |
|---|---|---|---|
| Flutter engine | 2013 The Flutter Authors | `fl-input`'s keys, text input and pointers (the Linux embedder's, with their tests); `fl-ui`'s pointer packet converter, runtime stage reader and fragment programs; `fl-text`'s font and style handling in part; `fl-shader`'s reflection, IPLR, shader bundles, includes and entry points, its test corpora and `shader_lib/` | [LICENSE-flutter](LICENSES/LICENSE-flutter) |
| Skia | Google Inc. | `fl-text`'s paragraph layout, line breaking, painting, queries and shaping (SkParagraph, SkShaper, SkUnicode) | [LICENSE-skia](LICENSES/LICENSE-skia) |
| glslang | 3Dlabs, LunarG, Google, ARM | `fl-shader`'s error messages, in glslang's words as impellerc prints them | [LICENSE-glslang](LICENSES/LICENSE-glslang) |
| flutter_scene | 2023 Brandon DeRosier | 14 of its shaders, and what they include, in `fl-shader`'s bundle corpus (`crates/fl-shader/tests/bundles`) | [LICENSE-flutter_scene](LICENSES/LICENSE-flutter_scene) |
| Dart SDK | 2012, the Dart project authors | the embedding headers in `third_party/dart-prebuilt/<version>/include`, `fl-dart-sys`'s bindings generated from them, and the patches in `tools/dart-prebuilt/patches` | [LICENSE-dart](LICENSES/LICENSE-dart) |

The Wayland protocols `fl-platform-wayland` is compiled from
(`crates/fl-platform-wayland/protocols`) each have their license at the top:
`agl-shell.xml` (Collabora) and `ivi-application.xml` (DENSO, BMW Car IT)
are MIT, and `simple-shell.xml` is RDK Management's under Apache-2.0, with
parts of Wayland's under its own permissive license.

`fl-dart` links the Dart VM statically, and with it ICU, zlib, BoringSSL,
libc++ and the VM's other dependencies. Their licenses come with the VM, in
the `NOTICES` file beside the library under
`third_party/dart-prebuilt/<version>/lib/<target>/<mode>/`: a product that
ships `fl-dart` ships that file.
