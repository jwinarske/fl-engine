//! A program's Vulkan stage as an emblema runtime effect: impellerc's
//! interface moved to the one emblema's effects read (decision D1).
//!
//! impellerc writes a fragment module whose uniforms are one block at set 0,
//! binding 64, and whose `FlutterFragCoord()` is an input at location 0.
//! emblema's effect pipelines bind the paint block at group 1, binding 0, and
//! hand an effect its position in the draw's own space at location 3
//! (emblema 0.4.4's `local` varying), which is what Impeller's
//! `runtime_effect.vert` passes as `_fragCoord`. The block's members keep
//! their offsets: the floats fl-ui packs are already in its std140 layout
//! ([`crate::runtime_stage::expand`]).
//!
//! naga reads the SPIR-V, the four changes are made in its IR, and both of
//! emblema's payloads are written from the result: SPIR-V for Vulkan and
//! GLSL ES 300 for GLES. The GLSL block is named after its struct, so the
//! struct is renamed `Paint` for GLES to find `Paint_block_0Fragment`, and
//! given the `std140` layout emblema's own build gives its shaders.

use naga::{AddressSpace, Binding, ResourceBinding, ShaderStage};

/// The entry point emblema builds an effect's pipeline with.
const ENTRY: &str = "fs_main";

/// Where emblema binds the paint block, which an effect's uniforms are.
const PAINT: ResourceBinding = ResourceBinding {
    group: 1,
    binding: 0,
};

/// Where impellerc puts the uniform block of a runtime stage for Vulkan.
const IMPELLERC_BLOCK: ResourceBinding = ResourceBinding {
    group: 0,
    binding: 64,
};

/// The location emblema's shared vertex stage writes the draw-space position
/// to, and impellerc's `_fragCoord` is read from.
const LOCAL: u32 = 3;

/// An effect, in the two forms emblema registers one in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effect {
    pub spirv: Vec<u32>,
    pub glsl_es: String,
}

/// `spirv`, impellerc's Vulkan stage, as an emblema effect; or why it cannot
/// be one.
pub fn adapt(spirv: &[u8]) -> Result<Effect, String> {
    let options = naga::front::spv::Options {
        // A fragment stage writes no position, so there is nothing to flip,
        // and the module should come back out as it went in.
        adjust_coordinate_space: false,
        strict_capabilities: false,
        block_ctx_dump_prefix: None,
    };
    let mut module = naga::front::spv::parse_u8_slice(spirv, &options)
        .map_err(|e| format!("its SPIR-V could not be read: {e}"))?;

    let fragments = module
        .entry_points
        .iter()
        .filter(|e| e.stage == ShaderStage::Fragment)
        .count();
    if fragments != 1 {
        return Err(format!("it has {fragments} fragment entry points, not one"));
    }
    module
        .entry_points
        .retain(|e| e.stage == ShaderStage::Fragment);
    let entry = &mut module.entry_points[0];
    entry.name = ENTRY.to_owned();

    // The position: every input at location 0, which impellerc gives
    // `_fragCoord` and nothing else.
    let mut moved = 0;
    for arg in &mut entry.function.arguments {
        if let Some(Binding::Location { location, .. }) = &mut arg.binding {
            if *location != 0 {
                return Err(format!("it reads an input at location {location}"));
            }
            *location = LOCAL;
            moved += 1;
        }
    }
    if moved > 1 {
        return Err(format!("it reads {moved} inputs at location 0"));
    }

    // The block. A uniform global anywhere else, or a second one, is not
    // impellerc's shape and would read from a binding nothing fills.
    let mut block = None;
    for (handle, global) in module.global_variables.iter() {
        match (global.space, &global.binding) {
            (AddressSpace::Uniform, Some(b)) if *b == IMPELLERC_BLOCK => {
                if block.replace(handle).is_some() {
                    return Err("it has two uniform blocks".to_owned());
                }
            }
            (AddressSpace::Uniform, Some(b)) => {
                return Err(format!(
                    "it has a uniform block at set {}, binding {}",
                    b.group, b.binding
                ));
            }
            (AddressSpace::Handle, _) => {
                return Err("it samples images, which fl-engine does not draw yet".to_owned());
            }
            _ => {}
        }
    }
    if let Some(handle) = block {
        let global = module.global_variables.get_mut(handle);
        global.binding = Some(PAINT);
        global.name = Some("paint".to_owned());
        let ty = global.ty;
        let mut renamed = module.types[ty].clone();
        renamed.name = Some("Paint".to_owned());
        module.types.replace(ty, renamed);
    }

    naga::compact::compact(&mut module);
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .map_err(|e| format!("it did not validate once adapted: {}", e.into_inner()))?;

    let pipeline = naga::back::spv::PipelineOptions {
        shader_stage: ShaderStage::Fragment,
        entry_point: ENTRY.to_owned(),
    };
    let spirv = naga::back::spv::write_vec(
        &module,
        &info,
        &naga::back::spv::Options::default(),
        Some(&pipeline),
    )
    .map_err(|e| format!("its SPIR-V could not be written: {e}"))?;
    let glsl_es = glsl(&module, &info)?;
    Ok(Effect { spirv, glsl_es })
}

/// The fragment stage as GLSL ES 300, as emblema's build writes its own: by
/// naga, with the paint block given `std140`, which GLSL ES 3.00 can only say
/// by qualifier and naga writes only beside a binding that version lacks.
fn glsl(module: &naga::Module, info: &naga::valid::ModuleInfo) -> Result<String, String> {
    let options = naga::back::glsl::Options {
        version: naga::back::glsl::Version::Embedded {
            version: 300,
            is_webgl: false,
        },
        ..Default::default()
    };
    let pipeline = naga::back::glsl::PipelineOptions {
        shader_stage: ShaderStage::Fragment,
        entry_point: ENTRY.to_owned(),
        multiview: None,
    };
    let mut out = String::new();
    naga::back::glsl::Writer::new(
        &mut out,
        module,
        info,
        &options,
        &pipeline,
        naga::proc::BoundsCheckPolicies::default(),
    )
    .and_then(|mut w| w.write().map(|_| ()))
    .map_err(|e| format!("its GLSL could not be written: {e}"))?;
    const DECLARATION: &str = "\nuniform Paint_block_";
    match out.matches(DECLARATION).count() {
        // No uniforms at all, which is a program, if a dull one.
        0 => Ok(out),
        1 => Ok(out.replace(DECLARATION, "\nlayout(std140) uniform Paint_block_")),
        n => Err(format!("its GLSL declares {n} paint blocks")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::runtime_stage::{self, Backend};

    fn vulkan_stage(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/shaders")
            .join(name);
        let mut stages = runtime_stage::decode(&std::fs::read(path).unwrap()).unwrap();
        stages.take(Backend::Vulkan).unwrap().shader
    }

    /// The adapted module has emblema's interface, read back from what was
    /// written rather than from the IR that wrote it.
    #[test]
    fn a_float_only_program_takes_emblema_s_interface() {
        for name in ["time.iplr", "ink_sparkle.iplr"] {
            let effect = adapt(&vulkan_stage(name)).unwrap();
            let bytes: Vec<u8> = effect.spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
            let back =
                naga::front::spv::parse_u8_slice(&bytes, &naga::front::spv::Options::default())
                    .unwrap();
            assert_eq!(back.entry_points.len(), 1, "{name}");
            let entry = &back.entry_points[0];
            assert_eq!(
                (entry.name.as_str(), entry.stage),
                (ENTRY, ShaderStage::Fragment)
            );
            let locations: Vec<u32> = entry
                .function
                .arguments
                .iter()
                .filter_map(|a| match a.binding {
                    Some(Binding::Location { location, .. }) => Some(location),
                    _ => None,
                })
                .collect();
            assert_eq!(locations, [LOCAL], "{name}: the position's location");
            let blocks: Vec<_> = back
                .global_variables
                .iter()
                .filter(|(_, g)| g.space == AddressSpace::Uniform)
                .map(|(_, g)| g.binding.clone())
                .collect();
            assert_eq!(blocks, [Some(PAINT)], "{name}: the uniform block");

            assert!(
                effect
                    .glsl_es
                    .contains("\nlayout(std140) uniform Paint_block_0Fragment"),
                "{name}: the block GLES binds by name"
            );
            assert!(
                effect.glsl_es.contains("_vs2fs_location3"),
                "{name}: the varying emblema's vertex stage writes"
            );
            assert!(effect.glsl_es.starts_with("#version 300 es"), "{name}");
        }
    }

    /// A program that samples is refused by name until images are drawn
    /// (plan step 6), not translated into one that reads unbound textures.
    #[test]
    fn a_program_that_samples_is_refused() {
        for name in ["layout.iplr", "stretch_effect.iplr"] {
            let e = adapt(&vulkan_stage(name)).unwrap_err();
            assert!(e.contains("images") || e.contains("SPIR-V"), "{name}: {e}");
        }
    }
}
