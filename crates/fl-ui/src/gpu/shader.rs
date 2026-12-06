//! `ShaderLibrary` and `Shader`: the shaders of a bundle, and what a
//! shader says of its own uniforms.

// The natives are named as the engine exports them.
#![allow(non_snake_case)]

use std::collections::HashMap;
use std::ffi::{c_int, c_void};
use std::sync::{Arc, Mutex};

use fl_dart_ffi::{args, guard, peer, sys};

use super::bundle::{self, Shader as Stage};

/// A shader, shared by its library and its Dart object: a bundle loaded
/// again changes it under both.
pub(super) struct Shared {
    /// Its stage as the bundle last read has it.
    stage: Arc<Stage>,
    /// The pipelines made of its module as it now is that the device has
    /// not refused, counted and never let go of: one that is gone counts
    /// still, as made, and is no longer heard of, so that one the device
    /// refuses after its object is collected counts too. With none it is
    /// dirty (`Shader::IsDirty`): so from the
    /// start, again when its bundle is read again with another module for
    /// it, and again when the device has refused every pipeline made of it
    /// (#135).
    made: u32,
    /// Which module of its this is, one more for each its bundle gave it:
    /// a pipeline of an earlier one, refused late, is no pipeline of this.
    module: u64,
}

impl Shared {
    fn dirty(&self) -> bool {
        self.made == 0
    }

    /// Its bundle gave it another module: no pipeline is made of that.
    fn changed(&mut self) {
        self.made = 0;
        self.module += 1;
    }
}

pub(super) type Handle = Arc<Mutex<Shared>>;

/// The library's peer: its shaders by name.
struct Library(HashMap<String, Handle>);

/// The shader's peer.
struct ShaderPeer(Handle);

fn shaders_of(parsed: Vec<(String, Stage)>) -> HashMap<String, Handle> {
    parsed
        .into_iter()
        .map(|(name, stage)| {
            let shared = Shared {
                stage: Arc::new(stage),
                made: 0,
                module: 0,
            };
            (name, Arc::new(Mutex::new(shared)))
        })
        .collect()
}

impl Library {
    /// Takes a bundle read again, as `ShaderLibrary::ReloadFromFlatbuffer`
    /// does: a shader that is still there is changed where it is, so the
    /// Dart objects made of it see the new one, and is dirty if its module
    /// is not what it was; one that is new is added; one that is gone is
    /// the library's no longer.
    fn reload(&mut self, parsed: Vec<(String, Stage)>) {
        let mut merged = HashMap::with_capacity(parsed.len());
        for (name, stage) in parsed {
            let handle = match self.0.remove(&name) {
                Some(handle) => {
                    {
                        let mut shared = handle.lock().unwrap_or_else(|e| e.into_inner());
                        if shared.stage.spirv != stage.spirv {
                            shared.changed();
                        }
                        shared.stage = Arc::new(stage);
                    }
                    handle
                }
                None => Arc::new(Mutex::new(Shared {
                    stage: Arc::new(stage),
                    made: 0,
                    module: 0,
                })),
            };
            merged.insert(name, handle);
        }
        self.0 = merged;
    }
}

/// # Safety
/// The isolate is current with an API scope open.
unsafe fn string(msg: &str) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe { sys::Dart_NewStringFromUTF8(msg.as_ptr(), msg.len() as isize) }
}

/// Why this thread has no device to make shaders for, as the context would
/// say it.
fn no_device() -> Option<&'static str> {
    match super::device() {
        Ok(_) => None,
        Err(super::NoDevice::None) => {
            Some("Flutter GPU needs a Vulkan device, and this run has none to draw with.")
        }
        Err(super::NoDevice::OffTheUiThread) => {
            Some("Flutter GPU is used from the root isolate, and this is another.")
        }
    }
}

/// The asset's bytes as a bundle, or the engine's words for an asset that
/// is not there.
fn asset(name: &str) -> Result<Vec<(String, Stage)>, String> {
    let bytes =
        crate::buffer::load_asset(name).ok_or_else(|| format!("Asset '{name}' not found."))?;
    bundle::parse(&bytes).map_err(|why| format!("Asset '{name}' is not a shader bundle ({why})"))
}

/// A `ByteData`'s bytes as a bundle.
///
/// `sentence` is the engine's for bytes that are no bundle, which differs
/// between a library being made and one being read again; why follows it.
///
/// # Safety
/// The isolate is current with an API scope open; `byte_data` is live.
unsafe fn bytes(
    byte_data: sys::Dart_Handle,
    sentence: &str,
) -> Result<Vec<(String, Stage)>, String> {
    // SAFETY: per this function's contract.
    let bytes = unsafe { args::bytes(byte_data) }
        .ok_or_else(|| "Shader bundle bytes must be a ByteData.".to_owned())?;
    bundle::parse(&bytes).map_err(|why| format!("{sentence} ({why})"))
}

/// `InternalFlutterGpu_ShaderLibrary_InitializeWithBytes`'s words.
const NOT_PARSED: &str = "Failed to parse the shader bundle bytes. The bytes must be a shader \
                          bundle compiled by a compatible impellerc.";
/// `ShaderLibrary::ReloadFromFlatbuffer`'s.
const NOT_REPARSED: &str = "Shader bundle could not be parsed.";

/// Makes the library's peer from what was read, or says why not: null for
/// done.
///
/// # Safety
/// The isolate is current with an API scope open; `wrapper` is live.
unsafe fn initialize(
    wrapper: sys::Dart_Handle,
    read: impl FnOnce() -> Result<Vec<(String, Stage)>, String>,
) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe {
        if let Some(why) = no_device() {
            return string(why);
        }
        match read() {
            Ok(parsed) => {
                // The modules are what it holds that the collector cannot
                // see: a tool that makes a library of every edit makes
                // many.
                let held: usize = parsed.iter().map(|(_, stage)| stage.spirv.len()).sum();
                match peer::attach(wrapper, Library(shaders_of(parsed)), held) {
                    Ok(()) => args::null(),
                    Err(e) => string(&format!("ShaderLibrary: {e}")),
                }
            }
            Err(why) => string(&why),
        }
    }
}

/// Takes a bundle read again into the library whose peer `raw` is.
///
/// # Safety
/// The isolate is current with an API scope open; `raw` is the VM's
/// pointer for the `ShaderLibrary`.
unsafe fn reinitialize(
    raw: *mut c_void,
    read: impl FnOnce() -> Result<Vec<(String, Stage)>, String>,
) -> sys::Dart_Handle {
    // SAFETY: per this function's contract.
    unsafe {
        if let Some(why) = no_device() {
            return string(why);
        }
        let parsed = match read() {
            Ok(parsed) => parsed,
            Err(why) => return string(&why),
        };
        match peer::with::<Library, _>(raw, |library| library.reload(parsed)) {
            Some(()) => args::null(),
            None => string("Shader bundle could not be parsed."),
        }
    }
}

/// `Handle Function(Handle, Handle)`: null, or why the asset is no library.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_ShaderLibrary_InitializeWithAsset(
    wrapper: sys::Dart_Handle,
    asset_name: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-parameter native: isolate current, scope open.
    guard(unsafe { args::null() }, || unsafe {
        let Some(name) = args::string(asset_name) else {
            return string("Asset name must be a string");
        };
        initialize(wrapper, || asset(&name))
    })
}

/// `Handle Function(Handle, Handle)`: null, or why the bytes are none.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_ShaderLibrary_InitializeWithBytes(
    wrapper: sys::Dart_Handle,
    byte_data: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-parameter native: isolate current, scope open.
    guard(unsafe { args::null() }, || unsafe {
        initialize(wrapper, || bytes(byte_data, NOT_PARSED))
    })
}

/// `Handle Function(Pointer<Void>, Handle)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_ShaderLibrary_ReinitializeWithAsset(
    library: *mut c_void,
    asset_name: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-parameter native, with the VM's pointer for the
    // receiver.
    guard(unsafe { args::null() }, || unsafe {
        let Some(name) = args::string(asset_name) else {
            return string("Asset name must be a string");
        };
        reinitialize(library, || asset(&name))
    })
}

/// `Handle Function(Pointer<Void>, Handle)`.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_ShaderLibrary_ReinitializeWithBytes(
    library: *mut c_void,
    byte_data: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: as `InternalFlutterGpu_ShaderLibrary_ReinitializeWithAsset`.
    guard(unsafe { args::null() }, || unsafe {
        reinitialize(library, || bytes(byte_data, NOT_REPARSED))
    })
}

/// `Handle Function(Pointer<Void>, Handle, Handle)`: the wrapper it was
/// given, now the shader of that name, or null if the library has none.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_ShaderLibrary_GetShader(
    library: *mut c_void,
    shader_name: sys::Dart_Handle,
    shader_wrapper: sys::Dart_Handle,
) -> sys::Dart_Handle {
    // SAFETY: a Handle-parameter native, with the VM's pointer for the
    // receiver.
    guard(unsafe { args::null() }, || unsafe {
        let Some(name) = args::string(shader_name) else {
            return args::null();
        };
        let Some(Some(handle)) =
            peer::with::<Library, _>(library, |library| library.0.get(&name).cloned())
        else {
            return args::null();
        };
        match peer::attach(shader_wrapper, ShaderPeer(handle), 0) {
            Ok(()) => shader_wrapper,
            Err(e) => {
                eprintln!("fl-ui: Shader: {e}");
                args::null()
            }
        }
    })
}

/// The shader's stage as it is now.
///
/// # Safety
/// `raw` is the VM's pointer for a `Shader`.
pub(super) unsafe fn stage_of(raw: *mut c_void) -> Option<Arc<Stage>> {
    // SAFETY: per this function's contract.
    unsafe {
        peer::with::<ShaderPeer, _>(raw, |shader| {
            Arc::clone(&shader.0.lock().unwrap_or_else(|e| e.into_inner()).stage)
        })
    }
}

/// A pipeline was made of the shader as it now is (`Shader::RegisterSync`).
///
/// # Safety
/// `raw` is the VM's pointer for a `Shader`.
///
/// The shader itself is given back, and which module of its the pipeline
/// is of, for the pipeline to say otherwise of later
/// ([`not_made_into_a_pipeline`]): the device makes the pipeline after
/// this, and may refuse it.
pub(super) unsafe fn made_into_a_pipeline(raw: *mut c_void) -> Option<(Handle, u64)> {
    // SAFETY: per this function's contract.
    unsafe { peer::with::<ShaderPeer, _>(raw, |shader| made(&shader.0)) }
}

/// Counts one more pipeline made of `shader` as it now is.
pub(super) fn made(shader: &Handle) -> (Handle, u64) {
    let mut shared = shader.lock().unwrap_or_else(|e| e.into_inner());
    shared.made = shared.made.saturating_add(1);
    (Arc::clone(shader), shared.module)
}

/// The device refused a pipeline that was made of `shader` when it had
/// the module `module`: one fewer is made of that, and none of the module
/// it has now if its bundle has given it another since.
pub(super) fn not_made_into_a_pipeline(shader: &Handle, module: u64) {
    let mut shared = shader.lock().unwrap_or_else(|e| e.into_inner());
    if shared.module == module {
        shared.made = shared.made.saturating_sub(1);
    }
}

#[cfg(test)]
pub(super) fn handle_for_test() -> Handle {
    Arc::new(Mutex::new(Shared {
        stage: Arc::new(super::pipeline::tests::vertex()),
        made: 0,
        module: 0,
    }))
}

/// As its bundle read again with another module for it.
#[cfg(test)]
pub(super) fn change_for_test(shader: &Handle) {
    shader.lock().unwrap_or_else(|e| e.into_inner()).changed();
}

#[cfg(test)]
pub(super) fn is_dirty(shader: &Handle) -> bool {
    shader.lock().unwrap_or_else(|e| e.into_inner()).dirty()
}

/// What a native answers for a uniform the shader has not got.
const NONE: c_int = -1;

fn answer(n: impl TryInto<c_int>) -> c_int {
    n.try_into().unwrap_or(NONE)
}

/// What `f` makes of the shader's stage and the name in `name`, or
/// [`NONE`].
///
/// # Safety
/// A Handle-parameter native, with the VM's pointer for the receiver.
unsafe fn of_named(
    shader: *mut c_void,
    name: sys::Dart_Handle,
    f: impl FnOnce(&Stage, &str) -> Option<c_int>,
) -> c_int {
    // SAFETY: per this function's contract.
    unsafe {
        let (Some(stage), Some(name)) = (stage_of(shader), args::string(name)) else {
            return NONE;
        };
        f(&stage, &name).unwrap_or(NONE)
    }
}

/// `Int Function(Pointer<Void>, Handle)`: the block's size, or -1.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Shader_GetUniformStructSize(
    shader: *mut c_void,
    struct_name: sys::Dart_Handle,
) -> c_int {
    // SAFETY: a Handle-parameter native, with the VM's pointer.
    guard(NONE, || unsafe {
        of_named(shader, struct_name, |stage, name| {
            Some(answer(stage.block(name)?.1.bytes))
        })
    })
}

/// `Int Function(Pointer<Void>, Handle, Handle)`: the member's offset in
/// its block, or -1.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Shader_GetUniformMemberOffset(
    shader: *mut c_void,
    struct_name: sys::Dart_Handle,
    member_name: sys::Dart_Handle,
) -> c_int {
    // SAFETY: a Handle-parameter native, with the VM's pointer.
    guard(NONE, || unsafe {
        let Some(member) = args::string(member_name) else {
            return NONE;
        };
        of_named(shader, struct_name, |stage, name| {
            let (_, block) = stage.block(name)?;
            Some(answer(
                block.members.iter().find(|m| m.name == member)?.offset,
            ))
        })
    })
}

/// `Int Function(Pointer<Void>, Handle)`: what the Dart side names the
/// block by when it binds one, or -1.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Shader_GetUniformStructIndex(
    shader: *mut c_void,
    struct_name: sys::Dart_Handle,
) -> c_int {
    // SAFETY: a Handle-parameter native, with the VM's pointer.
    guard(NONE, || unsafe {
        of_named(shader, struct_name, |stage, name| {
            Some(answer(stage.block(name)?.0))
        })
    })
}

/// `Int Function(Pointer<Void>, Handle)`: the same for a texture.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Shader_GetUniformTextureIndex(
    shader: *mut c_void,
    texture_name: sys::Dart_Handle,
) -> c_int {
    // SAFETY: a Handle-parameter native, with the VM's pointer.
    guard(NONE, || unsafe {
        of_named(shader, texture_name, |stage, name| {
            Some(answer(stage.texture(name)?.0))
        })
    })
}

/// `Bool Function(Pointer<Void>)`: whether no pipeline has been made of
/// its module as it now is.
#[no_mangle]
pub extern "C" fn InternalFlutterGpu_Shader_DebugIsDirty(shader: *mut c_void) -> bool {
    // SAFETY: `shader` is the VM's pointer for the receiver.
    guard(false, || unsafe {
        peer::with::<ShaderPeer, _>(shader, |shader| {
            shader.0.lock().unwrap_or_else(|e| e.into_inner()).dirty()
        })
        .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(spirv: &[u8]) -> Stage {
        Stage {
            stage: bundle::Stage::Fragment,
            entrypoint: "main".into(),
            inputs: Vec::new(),
            blocks: Vec::new(),
            textures: Vec::new(),
            writes: [bundle::ALL_COMPONENTS; bundle::LOCATIONS],
            spirv: spirv.to_vec(),
        }
    }

    /// A bundle read again changes each shader where it is: the handle a
    /// Dart object holds sees the new stage, dirty if its module changed
    /// and not otherwise; a new shader is added; one gone is let go of.
    #[test]
    fn a_bundle_read_again_changes_its_shaders_in_place() {
        let mut library = Library(shaders_of(vec![
            ("Same".into(), stage(&[1, 2, 3, 4])),
            ("Changed".into(), stage(&[1, 2, 3, 4])),
            ("Gone".into(), stage(&[1, 2, 3, 4])),
        ]));
        let held: HashMap<String, Handle> = library.0.clone();
        // As if a pipeline had been made of each.
        for shader in held.values() {
            assert!(is_dirty(shader), "dirty from the start");
            made(shader);
        }
        library.reload(vec![
            ("Same".into(), stage(&[1, 2, 3, 4])),
            ("Changed".into(), stage(&[9, 9, 9, 9])),
            ("New".into(), stage(&[5, 6, 7, 8])),
        ]);
        let mut names: Vec<&str> = library.0.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["Changed", "New", "Same"]);
        let of = |name: &str| {
            let shared = held[name].lock().unwrap();
            (shared.dirty(), shared.stage.spirv.clone())
        };
        assert_eq!(of("Same"), (false, vec![1, 2, 3, 4]));
        assert_eq!(of("Changed"), (true, vec![9, 9, 9, 9]));
        // Still held by its Dart object, as it was.
        assert_eq!(of("Gone"), (false, vec![1, 2, 3, 4]));
        assert!(library.0["New"].lock().unwrap().dirty(), "no pipeline yet");

        assert!(Arc::ptr_eq(&held["Same"], &library.0["Same"]));

        // A pipeline made of a shader and refused after its bundle is read
        // again: with the same module it is that module's, and the shader
        // is dirty again; with another it is none of the new one's.
        let mut library = Library(shaders_of(vec![
            ("Same".into(), stage(&[1, 2, 3, 4])),
            ("Changed".into(), stage(&[1, 2, 3, 4])),
        ]));
        let (same, same_module) = made(&library.0["Same"]);
        let (changed, changed_module) = made(&library.0["Changed"]);
        library.reload(vec![
            ("Same".into(), stage(&[1, 2, 3, 4])),
            ("Changed".into(), stage(&[9, 9, 9, 9])),
        ]);
        assert!(!is_dirty(&same) && is_dirty(&changed));
        made(&changed);
        not_made_into_a_pipeline(&same, same_module);
        not_made_into_a_pipeline(&changed, changed_module);
        assert!(is_dirty(&same), "its one pipeline was refused");
        assert!(!is_dirty(&changed), "one was made of its new module");
    }
}
