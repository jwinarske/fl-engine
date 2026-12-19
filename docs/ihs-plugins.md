# Hosting ivi-homescreen's plugins

> Design, first draft, 2026-12-19, for [#289](https://github.com/jwinarske/fl-engine/issues/289). **Nothing here is agreed, and no code starts until it is** (§2). Every recommendation is a proposal for the quorum to take, change or refuse.

**A Flutter app that uses an ivi-homescreen FFI plugin, `nav_map` or `ihs_wl_server` say, runs in fl-engine with the plugin's library unchanged. Linux comes first: it gets every capability first, and nothing done for macOS or Windows may cost it anything.**

Sources: ivi-homescreen at `5d48325` (ABI 1.31, as in v3.2.0): `shared/include/ihs/*.h`, `docs/PLUGIN_ABI.md`, `docs/PLATFORM_VIEW_NEGOTIATION.md`, `flutter_texture_registrar.h`. fl-engine at `2504c1e`, emblema 0.9.2. The plugins' own documents, on 2026-12-19. What was read and what was run are told apart in §9.

---

## 1. What This Is and Is Not

ivi-homescreen gives plugins built outside its tree one C library, `libihs_shared`. A plugin calls it for logging, tracing, configuration, location, platform views and external textures. The library holds the process's one copy of that state, and forwards what it cannot do itself to a host the shell installs. fl-engine would be such a host.

**Is:**
* loading the library, installing a host in it, and answering what plugins ask of that host
* platform views: the `flutter/platform_views` channel, the layer in a scene, and the surface paths a plugin's frames travel
* what has to change in ivi-homescreen's ABI for macOS and Windows, as requests to its maintainers

**Is not:**
* Flutter's method-channel plugins, or ivi-homescreen's in-tree ones (`FlutterDesktopPluginRegistrar`, the messenger)
* EGL: emblema draws with Vulkan here, so `ihs_pv_egl_context` and `TEXTURE_EGL_IMAGE` are answered as unsupported, which the ABI allows
* the library's optional parts: OSGi, MCP and semantics, each for a later design if it is needed
* a sandbox (D10)

## 2. Who Decides

The quorum has one reviewer from each platform. Who they are is to be filled in.

| Platform | Reviewer | Agreed |
|---|---|---|
| Linux (Wayland and KMS) | | |
| macOS | | |
| Windows | | |

Proposed rules:
* A decision in §5 is taken when all three agree. A reviewer may agree to a decision that does not touch their platform by saying so.
* Where platforms disagree, Linux's reviewer decides, as Linux is the first-class platform.
* A change to the ABI also needs ivi-homescreen's maintainers: it is their interface, and this quorum cannot change it. Those requests are gathered in §7.
* Review is on the pull request that adds this file. A decision taken is marked here with its date, and #289 follows.

## 3. Example Cases

The plugins that exist, and what each needs of a host. They are the test of every decision below.

| Case | What it is | Reaches the screen by | Needs of the host | Phase |
|---|---|---|---|---|
| [ihs_vss_location](https://github.com/toyota-connected/ihs_vss_location) | Vehicle speed and yaw rate for the location service | Nothing drawn | The library loaded, no more: the location service is inside it | 1 |
| [ihs_wl_server](https://github.com/toyota-connected/ihs_wl_server) | A Wayland server in the app's process: each client window is a widget | Platform view, one layer for each surface | Dma-buf layers, release fences, `presented` reports, the render device. **No GPU context** | 2 |
| [ihs_godot_view](https://github.com/jwinarske/ihs_godot_view) | A Godot game in a widget | Platform view, every path the ABI has | Dma-buf import, or any other path: it falls back by itself | 2 |
| [nav_map](https://github.com/toyota-connected/nav_map) | Navigation maps on a swappable map engine | Platform view or external texture, the app's choice | Best with the host's `VkDevice`; frame timing (`latch_lead_ns`, the frame clock) | 3 |
| [ihs_shadertoy_view](https://github.com/toyota-connected/ihs_shadertoy_view) | Shadertoy shaders | Platform view, dma-buf | The host's Vulkan or EGL context: it has no other way | 3 |
| [ihs_webrtc_view](https://github.com/jwinarske/ihs_webrtc_view) | Hardware-decoded WebRTC video | Platform view, a KMS plane or a YUV dma-buf | Planes, or YUV sampling, which emblema has not got | 4 |

Out of scope, and why: `osgi_dart`'s `osgi_ffi` needs the library's OSGi part. `ihs_carla_bridge` needs the frames ivi-homescreen's headless Vulkan backend exports, through another interface.

**All six are Linux plugins today.** None was found that builds for macOS or Windows, which is why those platforms' part is small at first (D8).

### 3.1 nav_map

The case that uses the most of the ABI. An app picks how the map is delivered, and can change it while it is shown:

* **As a platform view**, the map's frames are a layer of their own. Flutter draws nothing for a map frame.
  1. The app creates a view of type `views/nav-map`; the plugin's factory runs on the platform thread.
  2. The plugin asks what the host can take, then negotiates: dma-buf import where offered, else the shared-memory floor.
  3. Its engine thread renders into a ring of buffers and submits each with a fence. It may write a buffer again once that buffer's release fence fires.
  4. The host reports each frame shown (`presented`), and the plugin times its next frames by those reports and `latch_lead_ns`.
* **As a texture**, Flutter draws the map in its own frame, so widgets lie under and over it. With a Vulkan engine the frame is a `VkImage` on the host's device, registered through the registrar (D9), and paced by `ihs_pv_flutter_frame_clock`.

What it shows of the design:
* Without a Vulkan context from the host, its automatic choice is the GLES renderer, which needs the host's EGL display. fl-engine has none. So **nav_map needs phase 3, or its Vulkan renderer chosen in the app's pubspec and a device of its own**; the second has to be tried.
* It waits up to 250 ms for its engine thread inside `dispose` and some renegotiations, on the platform thread. In fl-engine that is the UI thread (D5), so a frame can be missed there.
* It finds the library's functions in the process and does not link the library, so how the library is loaded matters (D2).

### 3.2 ihs_wl_server

The best first platform view: it exercises the layer interface hard and never touches the host's GPU objects.

1. The app starts the server over FFI, and launches a client with `WAYLAND_DISPLAY` set to its socket.
2. A `WaylandToplevelView` widget creates a platform view; the server binds a client's window to it.
3. Each surface of the window is one layer with a stable id, submitted together with `ihs_pv_submit_layers`. Client dma-bufs go straight through. `wl_shm` surfaces are copied into linear dma-bufs of the server's own.
4. Input goes from the widget to the server over FFI, not through the host.
5. Frame callbacks fire when the host reports a frame shown.

What it shows of the design:
* **`presented` is not optional.** Without those reports its clients get no frame callbacks for what is on screen.
* Its `wl_shm` copies are `ARGB8888` or `XRGB8888`. fl-engine's import takes `ARGB8888` and `ABGR8888` only today, so the formats without alpha have to be added.
* It works on a Wayland desktop and on KMS, the two Linux ways fl-engine shows an app.

### 3.3 The others

* **ihs_godot_view** walks the paths in order (dma-buf, `VkImage`, EGLImage, shared memory), so it can test each one alone.
* **ihs_shadertoy_view** asks for the Vulkan context and then the EGL one to choose its producer, and has no CPU fallback. It is the smallest test of a shared device.
* **ihs_webrtc_view** asks for a plane or the floor, with NV12 or SAND128 frames. Its own notes say a Vulkan host without YUV conversion shows it as a red ramp.
* **ihs_vss_location** is the smallest case of all: if the library loads and logs, it works.

## 4. What There Is

| The ABI needs | fl-engine today |
|---|---|
| The library in the process | Not loaded |
| A host for platform views | None. dart:ui's `SceneBuilder.addPlatformView` has no native here, and nothing answers `flutter/platform_views` |
| External textures | Pixel buffers on every platform; dma-bufs on Linux. Exported from the executable, not through the library |
| Dma-buf import | Linux: `ARGB8888` and `ABGR8888`, up to four planes, the last four buffers of a texture kept |
| The Vulkan device, shared | emblema hands out its raw device and queue, but submits to the queue and presents on it **with no lock** |
| Tasks on the platform thread | Messages from any thread reach the UI thread's loop. Running a C function there is not one of them yet |
| The vertical blank | Known on KMS, Wayland, macOS and Windows |

Two things found while writing this are faults waiting to happen:

* **Texture type 4 means two things.** fl-engine took 4 for a dma-buf. ivi-homescreen's header has 4 as a `VkImage`. A plugin registering a `VkImage` here is accepted, then every frame is refused, as the two structs differ in size (D9).
* **The "software" path is a dma-buf too.** `SOFTWARE_SHM` buffers are linear dma-bufs, written between `DMA_BUF_IOCTL_SYNC` calls. #289 says they need no Linux graphics buffer, and that is wrong: macOS and Windows have no floor at all until the ABI gives them one (D8).

## 5. Decisions

In each: the options, then the recommendation. All are open.

### D1. Whose library

* **A. Host ivi-homescreen's library.** One copy of the state, one ABI, and plugins find the library they were built for. It is C++ that fl-engine does not build, and its pace is its maintainers'.
* **B. Implement the same ABI in Rust.** No C++, and our own platforms at our own pace. But it is 86 functions and the location service to write and then keep equal, and the ABI went from 1.23 to 1.31 between v3.1.0 and v3.2.0, under three weeks apart. A process that loaded both would have two copies of the state, which the library is built to prevent.
* **C. Host theirs on Linux, implement on the others.** Two behaviors to test for one interface.

**Recommended: A, on all platforms.** On Linux it is already what is installed and tested. Porting it to the other two is less work than writing it again, and helps ivi-homescreen too.

### D2. How it is loaded

* **A. Link it.** Simple, but fl-engine would not start where it is missing.
* **B. Open it at start-up if it is there.** Nothing changes where it is not.
* **C. Open it when a plugin first asks.** The host cannot know: a plugin opens the library itself, and some look for its functions in the process.

**Recommended: B**, before the app's `main`, with its symbols visible to the whole process on Linux and macOS, as `nav_map` and others look them up there. Looked for in the bundle's library directory first, then where the system looks on Linux, where a distribution may package it. It is never closed, so the missing `-z nodelete` on Apple's linker does not matter here. Windows has no process-wide lookup, so a plugin there opens the library by name.

With no library: one failed open at start-up, nothing printed, everything as now.

### D3. Who builds it, its name, and which versions

* **A. Each app brings it** in its bundle.
* **B. The system brings it**, as a Yocto image does.
* **C. fl-engine downloads a build**, as `cargo xtask fetch-prebuilt` does for the Dart VM.

**Recommended: A or B for running, C for CI only**, pinned by hash. fl-engine ships no copy, so nobody has to guess whose is loaded.

| Platform | Name | State |
|---|---|---|
| Linux | `libihs_shared.so.1` | The documented one |
| macOS | `libihs_shared.1.dylib` | Proposed, to be agreed with ivi-homescreen |
| Windows | `ihs_shared-1.dll` | Proposed, the same |

Versions: major 1, and minor 31 or newer. An older or different one is not hosted, and stderr says so once with both versions. The floor rises only when fl-engine needs something newer.

### D4. What comes first

* **A. Everything at once.** Nothing to show for a long time.
* **B. In phases, each finished on Linux by a real plugin working** (§6).
* **C. Textures only, and never platform views.** Much less to build: `nav_map` could work, and the other four that draw could not.

**Recommended: B.** A plugin is told what is missing in the ABI's own ways: a kind not offered, `IHS_PV_ERR_UNSUPPORTED`, a null entry in the host's table. Nothing is stubbed to look as if it works.

### D5. The platform thread

The ABI runs factories, callbacks and negotiation on "the platform thread".

* **A. The UI thread**, where Dart runs and where fl-engine already answers platform messages.
* **B. The window's thread.** On macOS that is the main thread, AppKit's. On Windows it is a thread that stops answering while a user drags the window's edge. On KMS there is none.
* **C. A new thread.** Clean, but each call from Dart then crosses threads, and the order against platform messages has to be kept by hand.

**Recommended: A, on every platform.** It is the one answer that is the same on all of them, and it costs Linux nothing. A plugin called over FFI is already on that thread, so `ihs_pv_is_platform_thread` says yes and it need not post. What it costs:
* a callback that blocks holds up the app's frames, so one over 8 ms is reported on stderr, at most once for each view
* on macOS, a plugin that needs AppKit's main thread has to go there itself. This is to be written in the plugin guide

### D6. How a view is drawn

* **A. In the scene**, as a texture the raster thread draws in its place among Flutter's layers. Clips, transforms, opacity and order are then right with no special cases.
* **B. Beside the scene**: a KMS plane, a Wayland subsurface, a `CALayer`. Not drawn by the GPU at all, which ivi-homescreen measured as nearly halving a frame's time in one case. But Flutter's layers above the view need a surface of their own, and not every transform can be done.
* **C. A first, then B on Linux where a plane fits**, deciding frame by frame.

**Recommended: C.** A is what every platform needs as a fallback in any case. B is worth most on Linux boards, so planes come in phase 4 and for KMS only. To leave room for it, a view's layers stay separate up to the raster thread and are not flattened on the way.

A new view frame with nothing else changed draws the last scene again without waking Dart, as a texture's does now.

### D7. Sharing the Vulkan device

`nav_map` and `ihs_shadertoy_view` render best, or only, on the host's device and queue. A queue may be used by one thread at a time, and emblema does not lock its own.

* **A. Never share it.** Plugins use their own device and send dma-bufs. `ihs_shadertoy_view` cannot run, and `nav_map` may not.
* **B. Share the device and queue, with a lock** taken around each submit and present, in emblema and in the loader functions handed to plugins. This is ivi-homescreen's way and what the ABI describes. The raster thread can then wait for a plugin's submit.
* **C. Share the device and give plugins a second queue.** No shared lock, but the ABI names one queue for everybody, the order of submits no longer orders the rendering, and the number of queues varies by device.

**Recommended: A in phase 2, then B in phase 3.** Phase 2 ships a useful plugin without touching the renderer. B needs a change in emblema, made so that it costs nothing while no plugin has asked for the device, and is measured on the boards before it is taken. The same lock gives `TEXTURE_VK_IMAGE` and `VkImage` textures.

### D8. Frames on macOS and Windows

The ABI passes frames as Linux file descriptors. A Windows handle does not fit, and neither system has dma-bufs.

* **A. Pixel-buffer textures only.** They work on all three today, with a copy for each frame.
* **B. `VkImage` on the shared device**, which is the same on every platform. It works for a plugin that draws with Vulkan on our device, and for no other.
* **C. New kinds for each system**: an IOSurface, a shared D3D handle. No copy, from any graphics API, and what video decoders there produce.
* **D. One generic "external handle" kind** for all. Smaller in the header, but its rules differ by system anyway, only less visibly.

**Recommended: A now, B when phase 3 reaches them, C when a plugin needs it.** With no plugin for either platform yet, C would be designed without a user. The two reviewers should say if they know of one. Already known for C: KosmicKrisp offers `VK_EXT_external_memory_metal`, and emblema does not use it yet. C would be a struct of its own in `IhsLayer`, as `vk_image` is, so nothing changes for Linux.

Both platforms also need a floor that is plain shared memory with no `ioctl`. That is an ABI request (§7).

### D9. Texture type 4

* **A. fl-engine moves its dma-buf type** to a number the header will not reach, and takes ivi-homescreen's meaning for 4.
* **B. Ask ivi-homescreen to move.** Theirs is released and has users.
* **C. Tell them apart by the struct's size.** Works until a struct grows.

**Recommended: A, before anything else here.** fl-engine has no published release, so few can depend on it. Until phase 3, a `VkImage` texture is refused at registration, where the plugin can see it.

### D10. What a plugin is trusted with

A plugin is native code in the app's process. It can already do all the app can, whatever the host does.

* **A. Trust it as any library in the bundle.**
* **B. Run plugins in a process of their own.** Real isolation, but a different ABI: these plugins are called over FFI and hand over pointers.
* **C. Ask for an opt-in** before a plugin gets the Vulkan device.

**Recommended: A.** An opt-in would promise a protection it does not give. What fl-engine does owe is to survive a plugin's mistakes where it can:
* every struct's size, every count, dimension, offset and stride is checked before it is used
* file descriptors are closed exactly once on every path, refused frames included
* the raster thread never waits on a plugin's fence: a frame not ready is left for the next, and the last one is shown again. Dma-buf textures wait up to a second today, which is not good enough for this
* buffers, layers and views have limits, and reaching one is said once
* a plugin that breaks Vulkan's rules on a shared device can lose the device for the app too. This is not preventable, and is to be written in the plugin guide

### D11. How it is tested

* **A. A small plugin of our own**, in C, built in CI.
* **B. The real plugins.** The real proof, but they bring toolchains, SDKs, tokens and their own failures.

**Recommended: A in CI for every pull request, B by hand at the end of each phase**, its results written here. The test plugin draws a known pattern down each path, compared to a golden as `apps/textures` is, and also does what a bad plugin does: wrong sizes, a fence that never fires, a submit after `dispose`.

## 6. Phases

A phase ends when its plugin works on Linux, on a desktop and on a board. The macOS and Windows columns follow Linux and never hold it up.

| Phase | Linux | macOS | Windows | Done when |
|---|---|---|---|---|
| 0 | D9's renumbering | The same | The same | The test registers type 4 and is refused |
| 1. The library | Load it; logging, tracing, configuration, assets path, platform tasks, frame clock, the texture registrar through it | The same, once it builds there | The same, once it builds there | `ihs_vss_location` gives an app a position |
| 2. Platform views | Channel, scene layer, dma-buf layers, the floor, fences, `presented` | Channel and scene layer, with no kinds to grant | The same as macOS | `ihs_wl_server` shows a GTK client in a widget, on Wayland and on KMS |
| 3. The shared device | The queue lock; `TEXTURE_VK_IMAGE`; `VkImage` textures | The same | The same | `nav_map` shows a map both ways; `ihs_shadertoy_view` runs |
| 4. Planes and YUV | KMS planes, YUV sampling | Not planned | Not planned | `ihs_webrtc_view` plays video on a plane |
| 5. Native frames | Not needed | IOSurface | Shared D3D handle | A plugin that needs them works |

**What holds in every phase, for Linux:**
* with no library installed, an app's frames, its start-up time and its memory are as they were, measured on a desktop and a board before and after
* no new library is linked into `fl-dart`
* the KMS and Wayland lanes stay as they are, and the plugin tests are added beside them

## 7. What to Ask of ivi-homescreen

Nothing has been asked yet. Each is for its maintainers to take or refuse:

1. The library built for macOS: without `--version-script` and `-z nodelete`, and without the DLT sink, which includes `sys/auxv.h`. The other core sources compiled unchanged.
2. The library built for Windows: the core includes `unistd.h` and `sys/socket.h`. Not tried.
3. The names in D3.
4. A shared-memory floor with no dma-buf in it, for macOS and Windows.
5. In phase 5, the two new kinds.
6. A range of texture types left for other hosts, so D9 does not happen again.

## 8. Open Questions

* Who are the three reviewers?
* Does `nav_map` run in phase 2 with its Vulkan renderer and its own device?
* Which allocator makes the floor's buffers on Linux: Vulkan memory exported as a linear dma-buf, which has to be mappable on each board, or GBM, which would be a new library to link?
* Which configuration keys do plugins read? fl-engine has no `config.toml`, so it would publish only what it knows: the view's size and scale, and the app's id.
* Does anyone have a plugin for macOS or Windows in view? It would change D8.

## 9. What Was Checked

* **Read:** the headers and documents above; each plugin's README; `nav_map`'s architecture document; fl-engine's and emblema's source for §4.
* **Run:** the library's core sources compiled and linked on macOS with Apple's clang, as a dylib of 86 exports. It was not loaded. `vulkaninfo` on KosmicKrisp for D8.
* **Not done:** no plugin has been run with fl-engine, on any platform. Nothing has been built on Windows. No cost has been measured.
