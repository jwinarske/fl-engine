//! A program's Vulkan stage as an emblema runtime effect: impellerc's
//! interface moved to the one emblema's effects read (decision D1).
//!
//! impellerc writes a fragment module whose uniforms are one block at set 0,
//! binding 64, and whose `FlutterFragCoord()` is an input at location 0.
//! emblema's effect pipelines bind the effect block at group 1, binding 1, and
//! hand an effect its position in the draw's own space at location 3
//! (emblema 0.4.4's `local` varying), which is what Impeller's
//! `runtime_effect.vert` passes as `_fragCoord`. The block's members keep
//! their offsets: the floats fl-ui packs are already in its std140 layout
//! ([`crate::runtime_stage::expand`]).
//!
//! A program that samples images has them split from their samplers first,
//! on the SPIR-V words ([`crate::spirv_images`]), since naga does not read
//! impellerc's combined image-samplers. Its images then move to the
//! bindings emblema's effects read: the first at binding 0 of group 0, the
//! one sampler they share at 1, the rest from 2.
//!
//! naga reads the SPIR-V, the four changes are made in its IR, and both of
//! emblema's payloads are written from the result: SPIR-V for Vulkan and
//! GLSL ES 300 for GLES. The GLSL block is named after its struct, so the
//! struct is renamed `Effect` for GLES to find `Effect_block_<N>Fragment`, and
//! given the `std140` layout emblema's own build gives its shaders. naga
//! names the GLSL sampler for an image after the image's binding,
//! `_group_0_binding_N_fs`, which is the name emblema's GLES backend binds.

use naga::{AddressSpace, Binding, ResourceBinding, ShaderStage, TypeInner};

/// The entry point emblema builds an effect's pipeline with.
const ENTRY: &str = "fs_main";

/// Where emblema binds the effect block, which an effect's uniforms are:
/// up to `RUNTIME_FLOATS`, packed at each effect's own length (emblema 0.4.7).
const EFFECT: ResourceBinding = ResourceBinding {
    group: 1,
    binding: 1,
};

/// The descriptor set impellerc puts a runtime stage's uniform block in for
/// Vulkan. Its binding is 64, the base, unless a sampler is declared before
/// the first float uniform: bindings go in declaration order and the block
/// takes the place of its first member, so it can be any of them.
const IMPELLERC_SET: u32 = 0;

/// The location emblema's shared vertex stage writes the draw-space position
/// to, and impellerc's `_fragCoord` is read from.
const LOCAL: u32 = 3;

/// The binding the shared sampler takes in emblema's effect layout.
const SAMPLER: ResourceBinding = ResourceBinding {
    group: 0,
    binding: 1,
};

/// The binding emblema gives the `index`th image an effect samples: zero,
/// then two upward, the sampler holding one (emblema's `image_binding`).
fn image_binding(index: usize) -> ResourceBinding {
    ResourceBinding {
        group: 0,
        binding: if index == 0 { 0 } else { index as u32 + 1 },
    }
}

/// An effect, in the two forms emblema registers one in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effect {
    pub spirv: Vec<u32>,
    pub glsl_es: String,
    /// How many images it samples, in `setImageSampler`'s order.
    pub images: usize,
    /// The float in its block where the images' filter qualities go, one
    /// per image; `None` where it samples none.
    pub sampling: Option<usize>,
}

/// `spirv`, impellerc's Vulkan stage, as an emblema effect; or why it cannot
/// be one. `block_floats` is the size of its uniform block in floats.
/// `filter` builds it to run as `ImageFilter.shader`, its first uniform the
/// input's size ([`crate::spirv_images::split`]).
pub fn adapt(spirv: &[u8], block_floats: usize, filter: bool) -> Result<Effect, String> {
    let split = crate::spirv_images::split(spirv, block_floats, filter)?;
    // What it draws into has four channels, and it is to write them all:
    // with no output at location 0, or one of fewer components, the rest
    // hold what the device likes (#178). impellerc's output and fl-shader's
    // have `out vec4`; an asset made by hand need not.
    match crate::gpu::bundle::writes(spirv).map(|writes| writes[0]) {
        Some(crate::gpu::bundle::ALL_COMPONENTS) => {}
        Some(0) => return Err("it writes no color at location 0".to_owned()),
        Some(_) => return Err("its color has fewer than four components".to_owned()),
        None => return Err("its SPIR-V could not be read".to_owned()),
    }
    let bytes: Vec<u8> = split.words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let options = naga::front::spv::Options {
        // A fragment stage writes no position, so there is nothing to flip,
        // and the module should come back out as it went in.
        adjust_coordinate_space: false,
        strict_capabilities: false,
        block_ctx_dump_prefix: None,
    };
    let mut module = naga::front::spv::parse_u8_slice(&bytes, &options)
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
    let mut images = Vec::new();
    let mut samplers = Vec::new();
    for (handle, global) in module.global_variables.iter() {
        match (global.space, &global.binding) {
            (AddressSpace::Uniform, Some(b)) if b.group == IMPELLERC_SET => {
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
            (AddressSpace::Handle, Some(b)) => match module.types[global.ty].inner {
                TypeInner::Image { .. } => images.push((b.binding, handle)),
                TypeInner::Sampler { .. } => samplers.push(handle),
                _ => return Err("it declares a resource that is not an image".to_owned()),
            },
            (AddressSpace::Handle, None) => {
                return Err("it declares an image with no binding".to_owned());
            }
            _ => {}
        }
    }
    if let Some(handle) = block {
        let global = module.global_variables.get_mut(handle);
        global.binding = Some(EFFECT);
        global.name = Some("effect".to_owned());
        let ty = global.ty;
        let mut renamed = module.types[ty].clone();
        renamed.name = Some("Effect".to_owned());
        module.types.replace(ty, renamed);
    }

    if images.len() != split.images || samplers.len() > 1 {
        return Err(format!(
            "its images did not split as expected ({} images, {} samplers)",
            images.len(),
            samplers.len()
        ));
    }
    images.sort_by_key(|(binding, _)| *binding);
    for (index, (_, handle)) in images.iter().enumerate() {
        module.global_variables.get_mut(*handle).binding = Some(image_binding(index));
    }
    for handle in samplers {
        module.global_variables.get_mut(handle).binding = Some(SAMPLER);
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
    Ok(Effect {
        spirv,
        glsl_es,
        images: split.images,
        sampling: split.sampling,
    })
}

/// The fragment stage as GLSL ES 300, as emblema's build writes its own: by
/// naga, with the effect block given `std140`, which GLSL ES 3.00 can only say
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
    const DECLARATION: &str = "\nuniform Effect_block_";
    match out.matches(DECLARATION).count() {
        // No uniforms at all, which is a program, if a dull one.
        0 => Ok(out),
        1 => Ok(out.replace(DECLARATION, "\nlayout(std140) uniform Effect_block_")),
        n => Err(format!("its GLSL declares {n} effect blocks")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::runtime_stage::{self, Backend, UniformType};

    /// A fixture's Vulkan stage adapted, as a load adapts it.
    fn adapted(name: &str) -> Result<Effect, String> {
        adapted_as(name, false)
    }

    /// The same, built as a paint's shader or as an image filter.
    fn adapted_as(name: &str, filter: bool) -> Result<Effect, String> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/shaders")
            .join(name);
        let mut stages = runtime_stage::decode(&std::fs::read(path).unwrap()).unwrap();
        let stage = stages.take(Backend::Vulkan).unwrap();
        let block: u64 = stage
            .uniforms
            .iter()
            .filter(|u| u.kind != UniformType::SampledImage)
            .map(|u| u.gpu_size())
            .sum();
        adapt(&stage.shader, block.div_ceil(4) as usize, filter)
    }

    /// A program writes all four components of its color: one whose
    /// stores are taken out writes none, and one whose output is made a
    /// vector of three writes too few (#178).
    #[test]
    fn a_program_writes_its_whole_color() {
        const OP_NOP: u32 = 1 << 16;
        const OP_TYPE_VECTOR: u32 = 23;
        const OP_STORE: u32 = 62;
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/shaders/time.iplr");
        let mut stages = runtime_stage::decode(&std::fs::read(path).unwrap()).unwrap();
        let stage = stages.take(Backend::Vulkan).unwrap();
        let block: u64 = stage
            .uniforms
            .iter()
            .filter(|u| u.kind != UniformType::SampledImage)
            .map(|u| u.gpu_size())
            .sum();
        let floats = block.div_ceil(4) as usize;
        assert!(adapt(&stage.shader, floats, false).is_ok());
        let words: Vec<u32> = stage
            .shader
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        // Each instruction's place, opcode and length.
        let mut instructions = Vec::new();
        let mut at = 5;
        while at < words.len() {
            let count = (words[at] >> 16) as usize;
            instructions.push((at, words[at] & 0xffff, count));
            at += count;
        }
        let bytes =
            |words: &[u32]| -> Vec<u8> { words.iter().flat_map(|w| w.to_le_bytes()).collect() };

        let mut unstored = words.clone();
        for &(at, op, count) in &instructions {
            if op == OP_STORE {
                unstored[at..at + count].fill(OP_NOP);
            }
        }
        assert_eq!(
            adapt(&bytes(&unstored), floats, false).unwrap_err(),
            "it writes no color at location 0"
        );

        let mut narrow = words.clone();
        for &(at, op, _) in &instructions {
            if op == OP_TYPE_VECTOR && narrow[at + 3] == 4 {
                narrow[at + 3] = 3;
            }
        }
        assert_eq!(
            adapt(&bytes(&narrow), floats, false).unwrap_err(),
            "its color has fewer than four components"
        );
    }

    /// The globals of what was written, read back.
    fn globals(spirv: &[u32]) -> Vec<(AddressSpace, Option<ResourceBinding>, String)> {
        let bytes: Vec<u8> = spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
        let back = naga::front::spv::parse_u8_slice(&bytes, &naga::front::spv::Options::default())
            .unwrap();
        back.global_variables
            .iter()
            .filter(|(_, g)| g.space != AddressSpace::Private)
            .map(|(_, g)| {
                let kind = match back.types[g.ty].inner {
                    TypeInner::Image { .. } => "image",
                    TypeInner::Sampler { .. } => "sampler",
                    _ => "block",
                };
                (g.space, g.binding.clone(), kind.to_owned())
            })
            .collect()
    }

    /// The adapted module has emblema's interface, read back from what was
    /// written rather than from the IR that wrote it.
    #[test]
    fn a_float_only_program_takes_emblema_s_interface() {
        for name in ["time.iplr", "ink_sparkle.iplr"] {
            let effect = adapted(name).unwrap();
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
            assert_eq!(blocks, [Some(EFFECT)], "{name}: the uniform block");

            assert!(
                effect
                    .glsl_es
                    .contains("\nlayout(std140) uniform Effect_block_0Fragment"),
                "{name}: the block GLES binds by name"
            );
            assert!(
                effect.glsl_es.contains("_vs2fs_location3"),
                "{name}: the varying emblema's vertex stage writes"
            );
            assert!(effect.glsl_es.starts_with("#version 300 es"), "{name}");
        }
    }

    /// A program that samples has its images at emblema's bindings, beside
    /// the one sampler they share, and on GLES under the names emblema's
    /// backend binds; validated by spirv-val where the host has it.
    #[test]
    fn a_program_that_samples_takes_emblema_s_image_bindings() {
        for (name, images) in [("layout.iplr", 2), ("stretch_effect.iplr", 1)] {
            let effect = adapted(name).unwrap();
            assert_eq!(effect.images, images, "{name}");
            let mut found = globals(&effect.spirv);
            found.sort_by_key(|(_, b, _)| b.as_ref().map(|b| (b.group, b.binding)));
            let mut expected = vec![(AddressSpace::Handle, Some(image_binding(0)), "image")];
            expected.push((AddressSpace::Handle, Some(SAMPLER), "sampler"));
            if images > 1 {
                expected.push((AddressSpace::Handle, Some(image_binding(1)), "image"));
            }
            expected.push((AddressSpace::Uniform, Some(EFFECT), "block"));
            let found: Vec<_> = found
                .iter()
                .map(|(s, b, k)| (*s, b.clone(), k.as_str()))
                .collect();
            assert_eq!(found, expected, "{name}");

            for i in 0..images {
                let binding = image_binding(i).binding;
                let sampler = format!("uniform highp sampler2D _group_0_binding_{binding}_fs;");
                assert!(
                    effect.glsl_es.contains(&sampler),
                    "{name}: {sampler}\n{}",
                    effect.glsl_es
                );
            }
            assert!(
                effect.glsl_es.contains("textureGrad("),
                "{name}: a gradient sample"
            );

            let path =
                std::env::temp_dir().join(format!("fl-ui-{}-{name}.spv", std::process::id()));
            let bytes: Vec<u8> = effect.spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
            std::fs::write(&path, bytes).unwrap();
            if let Ok(out) = std::process::Command::new("spirv-val")
                .args(["--target-env", "vulkan1.1"])
                .arg(&path)
                .output()
            {
                assert!(
                    out.status.success(),
                    "{name}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            let _ = std::fs::remove_file(&path);
        }
    }

    /// As an image filter, a program reads its input's size where it read
    /// its first uniform: one more size query than its paint build makes,
    /// which reads the uniform. Material's stretch_effect is one, run by the
    /// framework as ImageFilter.shader for Android's overscroll.
    #[test]
    fn a_filter_build_reads_its_input_s_size_for_its_first_uniform() {
        let paint = adapted_as("stretch_effect.iplr", false).unwrap();
        let filter = adapted_as("stretch_effect.iplr", true).unwrap();
        let sizes = |e: &Effect| {
            e.glsl_es
                .matches("textureSize(_group_0_binding_0_fs")
                .count()
        };
        assert_eq!(sizes(&filter), sizes(&paint) + 1, "{}", filter.glsl_es);
        assert_eq!(
            (filter.images, filter.sampling),
            (paint.images, paint.sampling)
        );

        let path = std::env::temp_dir().join(format!("fl-ui-{}-filter.spv", std::process::id()));
        let bytes: Vec<u8> = filter.spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
        std::fs::write(&path, bytes).unwrap();
        if let Ok(out) = std::process::Command::new("spirv-val")
            .args(["--target-env", "vulkan1.1"])
            .arg(&path)
            .output()
        {
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    /// A program with no image has no input, and one whose first uniform is
    /// not a vec2 has nowhere for the size: neither is an image filter.
    #[test]
    fn a_filter_needs_an_image_and_a_vec2_first() {
        let e = adapted_as("time.iplr", true).unwrap_err();
        assert!(e.contains("no image"), "{e}");
        let e = adapted_as("layout.iplr", true).unwrap_err();
        assert!(e.contains("not a vec2"), "{e}");
    }

    /// Every program in fl-shader's corpus, compiled by fl-shader, loads as
    /// it would from impellerc: wherever impellerc's own build of it adapts,
    /// as a paint's shader or as a filter, fl-shader's does too, with the
    /// images the stage lists. impellerc's programs with a `mat2` uniform
    /// do not adapt (naga refuses their column stride); fl-shader's must.
    #[test]
    fn fl_shader_s_programs_load_wherever_impellerc_s_do() {
        let corpus =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fl-shader/tests/corpus");
        let lib = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fl-shader/shader_lib");
        let mut frags: Vec<_> = std::fs::read_dir(&corpus)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "frag"))
            .collect();
        frags.sort();
        let adapt_stage = |bytes: &[u8], filter: bool| {
            let mut stages = runtime_stage::decode(bytes).unwrap();
            let stage = stages.take(Backend::Vulkan).unwrap();
            let samplers = stage
                .uniforms
                .iter()
                .filter(|u| u.kind == UniformType::SampledImage)
                .count();
            let block: u64 = stage
                .uniforms
                .iter()
                .filter(|u| u.kind != UniformType::SampledImage)
                .map(|u| u.gpu_size())
                .sum();
            adapt(&stage.shader, block.div_ceil(4) as usize, filter).map(|e| (e.images, samplers))
        };
        let mut failures = Vec::new();
        for frag in &frags {
            let name = frag.file_stem().unwrap().to_string_lossy().into_owned();
            let ours = fl_shader::compile(frag, &[corpus.clone(), lib.clone()]).unwrap();
            let theirs = std::fs::read(frag.with_extension("iplr")).unwrap();
            for filter in [false, true] {
                let mine = adapt_stage(&ours.iplr, filter);
                let reference = adapt_stage(&theirs, filter);
                match (&mine, &reference) {
                    (Ok((images, samplers)), _) if images != samplers => failures.push(format!(
                        "{name} (filter {filter}): {images} images, {samplers} samplers listed"
                    )),
                    (Err(e), Ok(_)) => failures.push(format!("{name} (filter {filter}): {e}")),
                    (Err(e), Err(_)) if !filter => {
                        failures.push(format!("{name}: {e}"));
                    }
                    _ => {}
                }
            }
        }
        assert!(frags.len() >= 124);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    /// A sampler declared before the first float uniform puts impellerc's
    /// block at binding 65, between the samplers at 64 and 66. It is the
    /// block all the same: both builds find it and take emblema's
    /// interface, the images in their declaration order.
    #[test]
    fn a_block_after_a_sampler_is_found_at_its_binding() {
        for filter in [false, true] {
            let effect = adapted_as("samplers_first.iplr", filter).unwrap();
            assert_eq!(effect.images, 2, "filter: {filter}");
            let mut found = globals(&effect.spirv);
            found.sort_by_key(|(_, b, _)| b.as_ref().map(|b| (b.group, b.binding)));
            let found: Vec<_> = found
                .iter()
                .map(|(s, b, k)| (*s, b.clone(), k.as_str()))
                .collect();
            assert_eq!(
                found,
                [
                    (AddressSpace::Handle, Some(image_binding(0)), "image"),
                    (AddressSpace::Handle, Some(SAMPLER), "sampler"),
                    (AddressSpace::Handle, Some(image_binding(1)), "image"),
                    (AddressSpace::Uniform, Some(EFFECT), "block"),
                ],
                "filter: {filter}"
            );
        }
    }
}
