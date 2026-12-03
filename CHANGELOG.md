# Changelog

Not published, no versions yet.

## Unreleased

### Flutter GPU

* Flutter GPU's textures as `dart:ui` images, and its surfaces: `Texture.asImage`, `Texture.fromImage` and `GpuImageSurface`, which is the library's last ten natives and all 73 of them. An image of a texture is the texture, drawn by the 2D renderer with nothing copied (emblema 0.6.4's `gpu_texture_image`), as what the texture holds when a frame draws it; one with nothing in it yet is drawn as nothing. A surface keeps the textures it hands out and hands one out again once nothing has it, as the engine's does, and its frame waits until its command buffer's submission is taken. What each call answers and what each image holds is the stock engine's, texel for texel (`apps/gpu_passes`, `lib/images.dart`). Where it is not: an image is made only of a single-sampled 2D texture a shader reads, in an RGBA, BGRA or float format, and a surface only in one of those; and `Texture.fromImage` takes only an image Flutter GPU made, a decoded image or a snapshot being the 2D renderer's own. A texture an image names is kept on the device until the frames that drew it are done, and goes with the application
* `package:flutter_gpu`'s natives are found: the library is not `dart:ui` and a compiled program's library takes no resolver, so `fl-dart` exports `InternalFlutterGpu_*` and the VM finds each in the process, as it does in the engine. fl-ui's `gpu` has them, 3.50.1's
* `gpu.gpuContext` answers for the raster thread's device, described once when it is made and read on the UI thread: the default color, stencil and depth-stencil formats in Impeller's order, the uniform alignment, four-sample targets, each compression family, and each pixel format for what the device does with it, where Impeller says yes to every format that is not compressed. A run with no device throws, saying so. `apps/gpu_context` in the app lane
* Flutter GPU's device buffers. The UI thread records and the raster thread, whose device it is, carries out: `createDeviceBuffer`, `createDeviceBufferWithCopy` and `overwrite` each check what they are asked on the UI thread, where a refusal is the call's answer, and send a command in the order they were called, through the queue a frame's scene and an image's pixels go by. A buffer is an id to the application and memory on the device, freed when its object is collected. `overwrite` is refused, whole, past the buffer's end; a buffer of no bytes, of more than 256 MiB, or past the 64 MiB an application's buffers may hold together is not made. What the device itself refuses is said of the buffer, and is the answer the next time it is used. `apps/gpu_buffers` in the app lane
* Flutter GPU's textures: `createTexture` and `Texture.overwrite`, recorded and carried out as the buffers are. A texture is refused by its shape on the UI thread: its size against the device's, its levels against its chain, its format against what the device does with it, four samples on anything but a render target of one level, a compressed one that is not sampled and whole blocks, a shader writing one, and an array, which waits on emblema. One asked to be transient and sampled is made and keeps its contents, as the engine makes it. A write is one level of one slice the texture has, of exactly that level's bytes. Textures hold 512 MiB together at most, each counted at every level, slice and sample. `apps/gpu_textures` in the app lane
* Flutter GPU's natives take Dart's `Int` as C's `int`: they took 64 bits, and the half of a register or stack slot that was not the argument was read with it. `Texture_Initialize` has thirteen arguments, most of them on the stack, and was the first to show it
* What Flutter GPU sends and the device has not yet taken is held to 64 MiB: a write past that waits for room, up to two seconds, and is refused if none comes. The bytes of a write are a copy nothing else counted, and a loop of writes while the raster thread waited on a display's flip could queue without limit. What the device refuses of a buffer or a texture whose object is already gone is no longer kept, and what the raster thread passes over once it has failed is said of the resource, where the application was left to take it as made. From a review of #125 after it merged
* A host-visible texture is made, written and read as a private one is, which the tests of textures had not asked: it is how flutter_scene makes most of what it writes. And what Flutter GPU has sent stays counted as waiting until the raster thread says it is carried out, where naming the sink again started the count over while one raster thread, outliving its app, still held what that app had sent. From a review of #126 after it merged
* Flutter GPU's copies: `CommandBuffer.copyBufferToTexture`, `copyTextureToBuffer` and `copyTextureToTexture`, which is 63 of the library's 73 natives. A copy is checked when it is made and kept in its place among the command buffer's passes, to be carried out in that order when the command buffer is submitted, all of it or none. `apps/gpu_passes` asks the stock engine and fl-engine for the same copies and the answers are the same line for line; what they moved is read back in fl-raster's tests, one of which copies bytes into a texture, samples it in a pass and copies the pass's target out, in one command buffer. Refused when a copy is made, where the engine leaves it to the driver: a buffer offset that is not a multiple of the format's texel size (four bytes for a stencil format), a texture onto itself, part of a compressed texture that is not whole blocks, a multisampled, transient or packed depth and stencil texture, and a copy into a command buffer already submitted. A copy that reads a texture nothing has written is taken, and its command buffer refused at `submit` until something has, as for a pass that samples one. A command buffer holds 4,096 copies at most, and they count with draws against what may be recorded and not submitted. The bytes a copy fills a buffer with are the device's until it has: the raster thread waits for it when that buffer is next written, and not before.
* Flutter GPU refuses at its own calls what the device would: a pass has as many color attachments as the device takes, where it was held to four; a viewport is as large and as far out as the device places one, where it was held to the texture size; and a uniform block whose members are longer than the device binds is refused when it is bound. Color attachments of one pass blend alike: a draw whose attachments are blended differently is refused, since that needs a device feature nothing asks for yet. A pass always sends the device a blend state for each of its color attachments, and keeps none for an attachment it has not got. The limits are the device's own, from emblema 0.6.2, which this moves to. emblema 0.6.2 also sets a stencil mask as a draw is recorded and builds a pipeline for a kind of pass, so an application that varies a mask, or clears a target in one pass and loads it in the next, no longer has a pipeline compiled for each. It holds a program to 1,024 pipelines: an application that draws one `RenderPipeline` with more different states than that has the command buffer that needs the next one refused when it is submitted, which is not something its calls are told.
* Flutter GPU, from the review of its passes. Draws recorded and not submitted are counted across every command buffer, 262,144 at most, and given back when their command buffer is submitted or collected; a draw past that is refused. The collector is still what frees a command buffer dropped unsubmitted, and is not told how much one holds. A shader is dirty again if the device refuses the pipeline that was made of it. A texture holds something to load or to sample once the command buffer that draws into it is submitted, and to a later pass of that same command buffer as soon as the earlier one begins; it was said to from the moment any pass began, submitted or not. A pass may be recorded reading what another command buffer draws before that one is submitted, and its own command buffer is refused at `submit` until it has been. And each different thing the device refuses is said once, sixteen of them at most, with a count of all of them as it doubles, where only the first four of a run were said.
* Flutter GPU draws: `createRenderPipeline`, `createCommandBuffer`, `createRenderPass`, `createBindingSet`, every `RenderPass` call and `CommandBuffer.submit`, which is 60 of the library's 73 natives. A pass is recorded on the UI thread, each draw whole and checked there, and its command buffer's passes are sent to the raster thread together when it is submitted, to be drawn in order after everything sent before them; a completion callback is told when the device has finished. Clip space has `y` up, as Impeller draws it on Vulkan, through a viewport turned over, which needs emblema 0.6.1. `apps/gpu_passes` asks the stock engine and fl-engine to make the same pipelines and record and submit the same passes, and what each call answers is the same line for line; what the passes drew is read back in fl-raster's test. Not yet: `VertexStepMode.instance`, a depth attachment at a level or slice past the first, a cube texture bound to a shader, `asImage` and surfaces.
* What the engine leaves to the driver is refused where the call can say so: a draw with a vertex buffer, uniform or texture missing, of more vertices or indices than their buffer view has, with a uniform range shorter than its block's members or off the device's alignment, sampling what its pass draws into or a texture that holds nothing, or loading an attachment that holds nothing. A vertex shader input that no attribute of a given layout feeds is refused when the pipeline is made. A submission is all of its passes or none: one the device refuses leaves the others undrawn, and its callback is told `false`. Unsubmitted draws are held to 65,536 a command buffer and count against what may wait for the device, so an application that submits faster than the device draws is held to its pace.
* Flutter GPU's shader bundles: `ShaderLibrary.fromAsset` and `fromBytes`, a shader by its name, and `UniformSlot`'s size and member offsets, which are what an application lays its uniforms out by. `apps/gpu_shaders` asks the stock engine and fl-engine the same questions of one bundle, and of another read into the same library after it, and the answers are the same line for line: a block's size is impellerc's, a shader is dirty until a pipeline is made of it, and a bundle read again changes its shaders where they are, so the objects and slots an application holds answer for the new ones. Only a bundle's Vulkan stages are read; a compute stage is left out. What is not a bundle is refused with the engine's words and why
* A bundle is an application's bytes, impellerc's `IPSB` flatbuffer, and is read as untrusted: every offset is checked, and what is read is held to what the file could hold. A flatbuffer's offsets may all point at one thing, so nine kilobytes could say sixty-four shaders of a million members each; read with a limit on each vector alone, 32 such shaders took a gigabyte. Tables looked at and bytes copied are now counted for the whole bundle. Two inputs, blocks or textures of one name are refused
* Flutter GPU is the root isolate's: its natives are found in the process by name, so an isolate `compute` spawns finds them where it finds none of dart:ui's, and is given no context
* emblema 0.6.0, with its `gpu` module: the device as a 3D API over it needs it, at the highest Vulkan version the loader and the device share
### Flutter 3.50.1

* The pin moves from Flutter 3.47.8 and Dart 3.13.7 to Flutter 3.50.1 and Dart 3.14.0, the SDK its engine DEPS names: the VM built from `fa8c1270` and published as `dart-prebuilt-3.14.0`, its headers and the bindings from them, and every lane's Flutter and stock SDK. The kernel format is 141
* The VM's embedding API: one isolate flag more, and a native assets table that asks whether an id is registered before it loads it; fl-dart-vm sets neither, so an `@Native` with no asset is found in the process as before
* `ImageFilter.shader` takes a filter quality for its input, the layer being filtered, which is sampled at the nearest texel whatever it says: `none` is what an application gets unless it says otherwise, and what the goldens draw
* `PlatformDispatcher.resetInternalState`, a test harness's call between its tests: nothing is dropped
* Skia's paragraph at 3.50.1, in fl-text: a placeholder's shift is from where shaping put its glyph, so a position inside one is found in it and not past it; placeholders are placed where bidi reordering puts them; and their boxes are returned in the order they were added. `apps/metrics` line for line against the stock engine
* fl-shader names a stage's SPIR-V entry point `main`, as impellerc leaves it, where it named it for the file as the IPLR does: Flutter 3.47's engine drew with either, and 3.50.1's `flutter_tester` draws with the other and then crashes as it ends. A lane's first run on a new pin has the stock impellerc in its cache and every later one fl-shader, so the stock goldens passed once and then failed. fl-shader's corpus is 3.50.1's impellerc output, 4 of its 127 references changed, and compares the module's entry point too
* Of the 22 apps with a reference from the stock engine, 20 are unchanged at 3.50.1. `gradients`' golden differs in 386 pixels of one cell and is the new engine's, within the tolerance fl-engine is compared at; `metrics`' differs in the line above

### Wonderous

* Dart plugins bound before `main`, as the engine binds them: `build.sh` compiles in the registrant `flutter build` generates, and fl-shell runs `_PluginRegistrant.register()`. A plugin whose Linux implementation is Dart alone (`path_provider_linux`, `shared_preferences_linux`) works
* `Isolate.spawn`, `Isolate.run` and Flutter's `compute`: an isolate in the program's group, set up as the root isolate is but without the embedder's dart:ui, as the engine refuses UI calls off the root isolate. `Isolate.spawnUri` is still refused
* `Uri.base`, the working directory, as the engine gives it to dart:core
* `apps/plugins` in the app lane
* `ColorFilter`, every kind, on a paint, an image, text and `saveLayer`, and `SceneBuilder.pushColorFilter`; `apps/color_filters` against the stock engine's golden
* `ImageFilter` (blur, dilate, erode, color, compositions) on a paint and through `saveLayer`, `SceneBuilder.pushImageFilter` and `pushBackdropFilter`; `apps/image_filters` against the stock engine's golden
* `SceneBuilder.pushShaderMask`; `Canvas.drawVertices` and `Vertices`; `apps/masks_and_meshes` against the stock engine's golden
* Every platform message is answered: what the Linux embedder has no handler or method for with an empty reply, which an optional channel reads as null, so a haptic, an orientation or a route report no longer waits forever. `flutter/platform`'s `SystemSound.play`, `System.initializationComplete`, `SystemNavigator.pop` and `System.exitApplication`, a cancelable exit put to the app first; leaving ends the loop. `apps/platform_calls` in the app lane
* `NetworkImage` over HTTPS, with the board's own trusted roots, as the stock engine's: the VM's TLS needed nothing. `apps/network_images` in the app lane, a loopback server with a certificate made by the test
* `PlatformDispatcher.requestDartPerformanceMode`: the VM's mode set, the one before returned, no idle time told the VM in the latency mode, as the engine does. Wonderous's screens to the details' four tabs, by a scripted tour in `docs/wonderous.md`
* `Path.combine` (`Path::op`): the paths flattened and combined by `i_overlay`, the result even-odd; `apps/path_ops` against the stock engine's golden
* emblema 0.4.0: a Raspberry Pi 4's display, a GBM buffer imported one row taller where v3dv reads past it; the advanced blend modes blended in the shader where the device's blend unit has none, which fl-raster asks for. Wonderous runs on the Pi 4's touch panel
* fl-raster says its first failed frame when it happens: a display run that stopped drawing looked hung until it ended
* `url_launcher_linux`'s two calls answered by fl-ui through a platform's launcher, by ivi-homescreen-plugins' rules: six schemes, `xdg-open` and its exit status, waited for off the UI thread with the reply sent when it exits. `run-app --open-urls` sets it; without it none is opened
* `url_launcher_linux` before 3.2.0: its method channel, `plugins.flutter.io/url_launcher_linux`, whose `canLaunch` and `launch` are answered by the same rules as the pigeon calls, a failed launch as the plugin's C side answered one (`Launch Error`, `Failed to launch URL: …`). `apps/platform_calls` makes both kinds of call
* `build.sh` writes the app's `version.json` and lays the app out as a Linux bundle, which `run-app` takes: `package_info_plus` finds the app's version beside a copy of `fl-dart` in it
* Every Wonderous screen drawn, by scripted tours: the timeline, the menu, the collection, the About dialog with the app's version, the artifact search and details, the photo viewer. Its videos fail on any Linux, the app making a web view controller with no Linux implementation (`docs/wonderous.md`)
* `fl-dart prepare` builds the advanced blend modes' in-shader pipelines too, on a device whose blend unit has none: a Pi 4's first `colorBurn` no longer stalls about 630 ms building one. emblema 0.4.1 builds the ones the draws use, where 0.4.0 built source-over ones
* `apps/blend_modes`, the fifteen advanced blend modes on a solid paint, a gradient's rounded rectangle and a layer, against the stock engine's golden. emblema 0.4.2: lavapipe's advanced blend ops left unused, since they made every varying flat and a circle under `multiply` drew nothing; CI blends those modes in the shader, as the boards do
* dart:io's blocking calls (files, directories, DNS) run at most twice the CPUs at once, from 4 to 32, where the SDK allows 32, each on a VM worker thread: Wonderous opening a wonder's page peaked at 36 threads, 16 with 4. `run-app --io-concurrency N` sets it
* The `Texture` widget: `SceneBuilder.addTexture`, and pixel-buffer textures registered through Flutter's desktop C API (`flutter_texture_registrar.h`), which `fl-dart` exports for a plugin's library to resolve: the copy callback runs on the raster thread, each texture one image on the device, a frame marked available drawn again without the framework. `apps/textures` against the stock engine's golden
* Dma-buf textures: a GPU-surface texture of type 4, fl-engine's (`crates/fl-ui/include/flutter_texture_dmabuf.h`), a dma-buf the raster thread imports through emblema 0.4.3 and samples where it lies, each buffer imported once, the last four a texture handed over kept; its acquire fence waited on, a visible size drawn of a larger buffer. Other GPU-surface types, the Windows ones and ivi-homescreen's GL texture, are refused. `apps/textures` with `FL_TEXTURE=dmabuf` against the same golden, a Vulkan device of the test producer's own drawing the frames
* Native assets: a package's code asset, which its build hook makes and `flutter build bundle` stages, bound by `@Native` through the bundle's `NativeAssetsManifest.json`, as the engine binds it: each isolate group given the VM's resolver, a bare library name looked for beside the program and in the bundle's `native_assets/linux/`. An id the manifest does not map still resolves in the process. `fl-dart` carries `RUNPATH $ORIGIN/lib`, so copied into a bundle it finds a library of the bundle's `lib/` by a bare name (`DynamicLibrary.open('libfoo.so')`), as the stock engine's library does. `build.sh` builds the bundle for the target, so a cross-built app's code assets are the target's, and puts them in the bundle's `lib/` too. firebase_ffi's example runs. `apps/native_assets` in the app lane

### Milestone 4: input

* Engine-to-framework messages, each answered once: by the framework, or with null at shutdown
* `fl-input`: events as data in `embedder.h`'s shape, sent from any thread; the Linux embedder's pointer, scrolling and touch managers, its key path and its text input model, ported with their unit tests
* `fl_ui::pointer`: `PointerData` packets and the engine's packet converter; `flutter/keyevent`, `flutter/keyboard`, `flutter/textinput`, the clipboard on `flutter/platform`, `flutter/mousecursor`
* `fl-input-script` and `run-app --input`: scripted input for CI. `counter` tapped, `text_field`, `keys`, `pointer` and `scroll` match the stock framework given the same input
* `fl-platform-kms` and `run-app --kms`, behind the `kms` feature: the seat (libseat), the display as emblema's scanout output, frames begun at the display's blanks, the seat's keyboards, mice, touchpads and touch screens (libinput), XKB keymaps and compose tables, the mouse cursor on the card's cursor plane, terminal switches, hotplug. All through drmkit 0.1.6
* A touchpad's pinch as a zoom and a rotation; a mouse unplugged takes its pointer
* Board kit: `fl-dart-kms` and the display's check; `run.sh --input`
* Lanes: soak with input, input latency reported and held to two frames, fuzz targets for the script, the input state and the channel decoders, the apps with input under ASan and TSan
* The no-C++ lane builds `fl-dart` with `kms`: the four system libraries linked, no C built
* `apps/cursors`, a cell for every system mouse cursor, in the app lane; `run-app --kms --capture`: Print Screen writes what the display shows, the cursor with it, to a PNG
* Ten-bit scanout with red and blue in their places (emblema 0.3.0): they were exchanged on the Pi 5's screen
* A display controller apart from the GPU: where it takes no buffer of the renderer's, its own card's through GBM. `run-app --kms --mode WxH[@HZ]`
* A switch of terminals under an app at rest brings its frame back; a cursor near the top and left edges of a display that reads its buffer as it scans is whole (drmkit 0.1.6)
* VisionFive 2 (RISC-V): the board kit's ten checks pass, the display at 1280x720 and 60 Hz with no blank missed
* Raspberry Pi 5: 60 Hz with no blank missed, input latency under one frame
* `run-app --times`: where the frames' time went, the UI thread's builds and the raster thread's stages
* emblema 0.3.1: a frame's draw on the VisionFive 2 from 12 to 14 ms to 9, the pass's multisample and stencil buffers kept between frames; `text_churn` holds 60 Hz there
* A display's frame is handed to the GPU and not waited for (emblema 0.3.2): its fence goes with the commit, and the next frame is recorded while it is drawn. The raster thread's 9 ms a frame on the VisionFive 2 is 3.5. `--times` counts the commits the thread waited for itself
* The pipelines the driver compiles are kept between runs (emblema 0.3.3), in `fl-engine/pipelines` under the user's cache directory, for `run-app --kms` and `prepare`: on the VisionFive 2, whose driver keeps nothing, the first hover and click no longer wait most of a second each
* `fl-dart prepare` builds what an app's first frames draw with (emblema 0.3.4): rounded rectangles, shadows and layers besides solid colors and text, a clip's mask as it is drawn, for the offscreen format and a display's two. Run once on a VisionFive 2 with nothing kept, 13.9 s, a first run's longest frame is 11.5 ms; it was 830
* A release build is built for size: link-time optimized, `opt-level = "s"`, stripped. `fl-dart` on x86_64 from 15.0 MB to 10.4, 10.8 with `kms`
* The JPEG, GIF and WebP decoders are features of `fl-dart`, on by default; PNG is always read. An image in a format left out is refused by name. With none, `fl-dart` on x86_64 is 10.07 MB, 0.3 MB less
* The dictionaries Thai, Lao, Khmer and Burmese break by are the feature `dictionary` of `fl-dart`, on by default, 1.1 MB. With the decoders, the dictionaries and secure sockets all left out, `fl-dart` on x86_64 is 7.35 MB
* A Dart VM prebuilt without dart:io's secure sockets, `aot-nossl` for each target, and the feature `no-secure-sockets` that links it: no BoringSSL in `fl-dart`, 8.75 MB on x86_64 where the default is 10.37, 8.45 MB with the image decoders left out too. A TLS connection from Dart throws `ArgumentError`. Published with the pin's release, `cargo xtask fetch-prebuilt --mode aot-nossl`; the L2 suite runs on it too
* A board kit on that VM, `fl-dart-board-kit-<target>-nossl` (`tools/board-kit/build.sh ... nossl`), built and run under qemu by the cross lane for aarch64 and riscv64
* On that VM a refused TLS connection closes the socket it had opened: `SecureSocket.connect` and HTTPS threw `ArgumentError` and left it open, a descriptor for every attempt, and a script that tried did not exit. `SecurityContext()` no longer throws by itself; putting a key or a certificate into one does
* An app's first frame is recorded in 7 ms on the VisionFive 2 where it took 45: the glyph atlas is put on the device when the raster thread starts, a device's first image write being 40 ms there. A frame with no new glyph no longer sets up a font's hinting for each run of text, 1.2 ms of each of the counter's frames on that board
* A device takes its memory in blocks the size of its target (emblema 0.3.5): 64 MiB at 1280x720 where every device took 256 and 64 MiB whatever it used. On the VisionFive 2, whose driver backs a block with pages when it is made, a running app takes about 100 MB of the board's memory where it took 355, and the raster thread starts 130 ms sooner
* On a driver with one kind of memory, the Pi 5's, those blocks hold its images too (emblema 0.3.6): with 0.3.5 each came from a small block or had an allocation of its own, and a first draw took 9.6 ms. It takes 0.9, and a hover's longest draw 1 ms where it was 21 before either
* A display's run keeps what the app needed of the device's memory, in `fl-engine/memory` beside the pipelines, and the next run of it takes a block of that and one frame more (emblema 0.3.7): 96 MiB where it was 128 for an app with no layers on a Pi 5 at 1280x1440. `--times` prints a `memory:` line
* The frames in flight share one multisample and one stencil buffer (emblema 0.3.8), where each had its own: on a Pi 5 an app holds about half the GPU memory it did, 64 MiB where it was 122 for one with no layers at 1280x1440, and at 3840x2160 a hover makes one memory block in its frames where it made three
* An app that needs more than a memory block holds makes the pass's multisample and stencil buffers once it is first idle, and the block they need with them: at 3840x2160 on a Pi 5 the counter's hover drew in 2.2 ms at the longest where it took 78. `memory:` says how long it took, `ahead_ms`
* A run with no figure for the app takes a block of twelve of its target's frames where it took eighteen: no app in the tree allocates more than 8.3 since emblema 0.3.8. 88 MiB at 1280x1440 where it was 128, 44 at 1280x720 where it was 64

### Milestone 3: images and text (in progress)

* `fl-assets` and `build.sh` bundles: `flutter/assets`, `ImmutableBuffer`, asset keys confined to the bundle. `flutter create`'s counter app renders with no Dart error, text drawn as nothing
* `fl-image`: PNG, JPEG, GIF, WebP on one decode thread, behind a pixel limit; 22 image natives; GPU image cache in fl-raster. `images` matches its golden
* Impeller parity: goldens rendered with `--enable-impeller`; `drawShadow` as Impeller draws it; `FilterQuality.high` as mipmapped linear. `shadows` matches its golden

### Milestone 2: dart:ui (in progress)

* `fl-dart-ffi`, `fl-ui`, `fl-shell`: dart:ui natives FFI-first, peers on native-field wrappers, the embedder's runtime hooks
* `fl-dart run-app`: a Flutter app's libapp.so to its first frame
* `fl-raster` and `run-app --png`: the frame drawn by emblema offscreen. colored_box exact in every pixel
* Paint decoded from dart:ui's ByteData
* `tools/flutter-app/build.sh`: libapp.so from the pinned Flutter release, no desktop shell
* Flutter app lane in CI
* JIT timeline recorder off: isolate cycles no longer grow about 130 bytes each
* The drawing set: Canvas, Path, clip and opacity layers; 79 natives in all. `shapes` matches the stock engine's golden within its recorded tolerance
* `fl-dart run-app --ops`: a frame's layers and draws
* Every dart:ui native called by an app, checked (`run-app --natives`, `apps/natives`); `Path::contains`; peer-borrow compile-fail case
* M2 apps on the JIT VM from kernel (`build.sh ... kernel`), frames identical to AOT; under ASan and TSan, clean
* `fl-dart app-cycle` and `run-app --hz`: M2 apps in the soak lane, 1,000 lifecycles and 10,000 ticker frames flat; three under valgrind memcheck, clean
* `material`: MaterialApp to its golden; `flutter/restoration` answered asynchronously; `SceneBuilder::addRetained`. 83 natives
* The frame loop: `ScheduleFrame`, a 60 Hz vsync clock, `_beginFrame`/microtasks/`_drawFrame`; a raster thread owning the device. `ticker` and `frame_order` apps; `run-app --frames N`

### Milestone 1: Dart VM hosted from Rust

* AOT (`fl-dart run-aot`) and JIT (`fl-dart run`) runtimes
* Dart 3.13.7, matching Flutter stable's engine pin
* libapp.so from the Flutter tooling, loaded with dlopen as the Flutter engine does
* First engine native: dart:ui print via `@Native` `DartRuntimeHooks::Logger_PrintString` and `Dart_SetFfiNativeResolver`
* Isolate thread affinity, enter/exit pairing and handle lifetime enforced by types, 7 compile-fail cases
* FFI: Dart to Rust via `DynamicLibrary.process()`, Rust to Dart via `NativePort` from any thread
* Typed errors: `UnhandledException` with Dart stack trace, `SnapshotVersionMismatch` naming both versions
* Prebuilt VM archives for x86_64 (jit, aot), aarch64 and riscv64 (aot), built in CI, checksum-verified on fetch
* dart:io linked through a C shim, needed for Timer
* Bindings generated ahead of time (`cargo xtask bindgen`), no libclang at build time
* aarch64 and riscv64 lanes under qemu: L2 and unit tests in CI
* Leak and soak lanes: 1,000 isolate cycles, 100 VM lifecycles, valgrind memcheck (AOT)
* Racing posts to one `NativePort` from 8 threads, in L2 and soak
* ASan and TSan lanes: sanitizer VM builds (`jit-asan`, `jit-tsan`), Rust built with `-Zsanitizer`
* No-C++-toolchain lane (exit criterion 8)
* Board kit for Pi 5 and VisionFive 2: `tools/board-kit/`, PASS/FAIL per exit criterion
* Finalizable peer test
* Exit report: docs/m1-exit.md

### Fixed

* AOT runtime needs `--precompilation`, otherwise the first native call crashes
* `Dart_SetVMFlags` must be called once, even with no flags, before `Dart_Initialize`
* Snapshot open closed its own library on return, VM read zeros
* VM toolchain uses libc++ ABI v2 (`std::__2`); archive now carries its own libc++
* dart:io network profiling disabled, needs the VM service which is not in milestone 1
* `fl-dart run-aot hello.aot` failed for a bare file name (dlopen searched the loader path)
* L2 tests compiling the same program raced on one output file
* `main(List<String> args)` run with no arguments got null and threw; now an empty list
* Archives no longer carry the unused ELF loader
* Run loop test assumed an order between two due timers that Dart does not promise

### Not yet

* dart:ui and rendering (milestone 2)
