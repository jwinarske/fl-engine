//! What a pipeline was built of, as a line of text: what a run of an
//! application says it drew with, and `fl-dart prepare` builds again on
//! another machine before the application first runs there.
//!
//! A bundle holds shaders, and not which vertex shader is drawn with which
//! fragment shader, nor the state and the kind of pass they are drawn in,
//! all of which a driver compiles for. Only a run knows those. A recipe
//! names its shaders by what they are, and not where, so it is found in
//! whichever bundle has them, and in none once they have changed.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::sync::Arc;

use super::bundle::{Shader, LOCATIONS};
use super::pass::{Blend, DrawState, StencilFace};
use super::pipeline::{self, Attribute, PipelineSpec, Scalar};

/// The first line of a file of recipes.
pub const HEADER: &str = "fl-engine gpu pipelines 1";

/// The most different recipes one file has, and the longest line: past what
/// an application draws with (flutter_scene's examples draw with a few tens
/// each), and a bound on how long a file may keep a driver compiling.
pub const MAX_RECIPES: usize = 4 << 10;
const MAX_LINE: usize = 4 << 10;

/// [`Target::depth_stencil`] where it is the format the device gives an
/// application that names none, which is another device's other one. An
/// application that named that format itself is recorded as this too, being
/// no different to look at. No `PixelFormat`'s index.
pub const DEFAULT_DEPTH_STENCIL: u32 = 0;

/// A shader by its module: how long it is, and its 64-bit FNV-1a hash. It
/// tells apart the shaders of one application; a file that names another
/// than it meant builds a pipeline nothing draws with, and no more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShaderId {
    hash: u64,
    len: usize,
}

impl ShaderId {
    pub fn of(spirv: &[u8]) -> Self {
        let hash = spirv.iter().fold(0xcbf2_9ce4_8422_2325, |h: u64, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        });
        Self {
            hash,
            len: spirv.len(),
        }
    }

    fn parse(s: &str) -> Option<Self> {
        let (hash, len) = s.split_once('-')?;
        Some(Self {
            hash: u64::from_str_radix(hash, 16).ok()?,
            len: len.parse().ok()?,
        })
    }
}

impl std::fmt::Display for ShaderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:016x}-{}", self.hash, self.len)
    }
}

/// The shaders recipes are looked up in.
pub type Shaders = HashMap<ShaderId, Arc<Shader>>;

/// The kind of pass a pipeline is built for: each attachment's
/// `PixelFormat` index, and the samples they all have. Whether it resolves
/// is left out: Vulkan holds a pass of one subpass that does compatible with
/// one that does not, so a pipeline built for either draws in both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub colors: Vec<u32>,
    /// Or [`DEFAULT_DEPTH_STENCIL`].
    pub depth_stencil: Option<u32>,
    pub samples: u32,
}

/// One pipeline as the device builds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipe {
    pub vertex: ShaderId,
    pub fragment: ShaderId,
    pub strides: Vec<u32>,
    pub instanced: Vec<bool>,
    pub attributes: Vec<Attribute>,
    pub state: DrawState,
    pub target: Target,
}

fn join<T>(items: &[T], mut item: impl FnMut(&T) -> String) -> String {
    if items.is_empty() {
        return "-".to_owned();
    }
    items.iter().map(&mut item).collect::<Vec<_>>().join(",")
}

fn split<T>(s: &str, item: impl Fn(&str) -> Option<T>) -> Option<Vec<T>> {
    if s == "-" {
        return Some(Vec::new());
    }
    s.split(',').map(item).collect()
}

/// `N` numbers with colons between them.
fn numbers<const N: usize>(s: &str) -> Option<[u32; N]> {
    let mut out = [0; N];
    let mut parts = s.split(':');
    for slot in &mut out {
        *slot = parts.next()?.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

fn flag(n: u32) -> Option<bool> {
    match n {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

impl Recipe {
    /// The recipe of `spec` drawn with `state` into `target`. The stencil
    /// masks are left out, which no pipeline is built for, and so are the
    /// blends past the last attachment.
    pub fn of(spec: &PipelineSpec, state: &DrawState, target: Target) -> Self {
        let shaders = [&spec.vertex, &spec.fragment].map(|s| ShaderId::of(&s.spirv));
        Self::with(shaders, spec, state, target)
    }

    /// [`Recipe::of`], the ids of the vertex and the fragment shader known:
    /// a hash of each whole module, which is not for every draw.
    pub fn with(
        [vertex, fragment]: [ShaderId; 2],
        spec: &PipelineSpec,
        state: &DrawState,
        target: Target,
    ) -> Self {
        let face = |f: &StencilFace| StencilFace {
            read_mask: u32::MAX,
            write_mask: u32::MAX,
            ..*f
        };
        let mut state = state.clone();
        state.blend.resize(target.colors.len(), Blend::default());
        state.stencil_front = face(&state.stencil_front);
        state.stencil_back = face(&state.stencil_back);
        Self {
            vertex,
            fragment,
            strides: spec.strides.clone(),
            instanced: spec.instanced.clone(),
            attributes: spec.attributes.clone(),
            state,
            target,
        }
    }

    /// Its line, without the newline.
    pub fn line(&self) -> String {
        let s = &self.state;
        let face = |f: &StencilFace| {
            format!(
                "{}:{}:{}:{}",
                f.compare, f.stencil_failure, f.depth_failure, f.depth_stencil_pass
            )
        };
        let buffers: Vec<_> = self.strides.iter().zip(&self.instanced).collect();
        let mut line = format!("vertex={} fragment={}", self.vertex, self.fragment);
        // Writing to a string does not fail.
        let _ = write!(
            line,
            " buffers={} attributes={} state={}:{}:{}:{} depth={}:{} front={} back={} blend={} \
             colors={} depth_stencil={} samples={}",
            join(&buffers, |(stride, instanced)| format!(
                "{stride}:{}",
                u32::from(**instanced)
            )),
            join(&self.attributes, |a| {
                let scalar = match a.scalar {
                    Scalar::Float => 0,
                    Scalar::Uint => 1,
                    Scalar::Sint => 2,
                };
                format!(
                    "{}:{}:{scalar}:{}:{}",
                    a.location, a.buffer, a.components, a.offset
                )
            }),
            s.primitive,
            s.polygon_mode,
            s.cull_mode,
            s.winding,
            u32::from(s.depth_write),
            s.depth_compare,
            face(&s.stencil_front),
            face(&s.stencil_back),
            join(&s.blend, |b| format!(
                "{}:{}:{}:{}:{}:{}:{}",
                u32::from(b.enabled),
                b.color_operation,
                b.source_color,
                b.destination_color,
                b.alpha_operation,
                b.source_alpha,
                b.destination_alpha
            )),
            join(&self.target.colors, u32::to_string),
            self.target.depth_stencil.map_or_else(
                || "-".to_owned(),
                |f| match f {
                    DEFAULT_DEPTH_STENCIL => "default".to_owned(),
                    f => f.to_string(),
                }
            ),
            self.target.samples,
        );
        line
    }

    /// The recipe a line is, every field once and in [`Recipe::line`]'s
    /// order, or `None`. What its numbers name is for the device to say.
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split(' ');
        let mut field = |name: &str| fields.next()?.strip_prefix(name)?.strip_prefix('=');
        let vertex = ShaderId::parse(field("vertex")?)?;
        let fragment = ShaderId::parse(field("fragment")?)?;
        let buffers = split(field("buffers")?, |s| {
            let [stride, instanced] = numbers(s)?;
            Some((stride, flag(instanced)?))
        })?;
        let attributes = split(field("attributes")?, |s| {
            let [location, buffer, scalar, components, offset] = numbers(s)?;
            Some(Attribute {
                location,
                buffer,
                scalar: match scalar {
                    0 => Scalar::Float,
                    1 => Scalar::Uint,
                    2 => Scalar::Sint,
                    _ => return None,
                },
                components,
                offset,
            })
        })?;
        let [primitive, polygon_mode, cull_mode, winding] = numbers(field("state")?)?;
        let [depth_write, depth_compare] = numbers(field("depth")?)?;
        let face = |s: &str| {
            let [compare, stencil_failure, depth_failure, depth_stencil_pass] = numbers(s)?;
            Some(StencilFace {
                compare,
                stencil_failure,
                depth_failure,
                depth_stencil_pass,
                ..StencilFace::default()
            })
        };
        let stencil_front = face(field("front")?)?;
        let stencil_back = face(field("back")?)?;
        let blend = split(field("blend")?, |s| {
            let [enabled, color_operation, source_color, destination_color, alpha_operation, source_alpha, destination_alpha] =
                numbers(s)?;
            Some(Blend {
                enabled: flag(enabled)?,
                color_operation,
                source_color,
                destination_color,
                alpha_operation,
                source_alpha,
                destination_alpha,
            })
        })?;
        let colors = split(field("colors")?, |s| s.parse().ok())?;
        let depth_stencil = match field("depth_stencil")? {
            "-" => None,
            "default" => Some(DEFAULT_DEPTH_STENCIL),
            format => Some(
                format
                    .parse()
                    .ok()
                    .filter(|f| *f != DEFAULT_DEPTH_STENCIL)?,
            ),
        };
        let samples = field("samples")?.parse().ok()?;
        if fields.next().is_some()
            || colors.len() > LOCATIONS
            || blend.len() != colors.len()
            || (colors.is_empty() && depth_stencil.is_none())
            || !matches!(samples, 1 | 4)
        {
            return None;
        }
        let (strides, instanced) = buffers.into_iter().unzip();
        Some(Self {
            vertex,
            fragment,
            strides,
            instanced,
            attributes,
            state: DrawState {
                primitive,
                polygon_mode,
                cull_mode,
                winding,
                blend,
                depth_write: flag(depth_write)?,
                depth_compare,
                stencil_front,
                stencil_back,
            },
            target: Target {
                colors,
                depth_stencil,
                samples,
            },
        })
    }

    /// The pipeline to make of `shaders`, with the layout and the fragment
    /// shader's outputs checked as an application's are; `Ok(None)` if they
    /// have not both of its shaders. What the device has not got is for it
    /// to say.
    pub fn spec(&self, shaders: &Shaders) -> Result<Option<PipelineSpec>, String> {
        let (Some(vertex), Some(fragment)) =
            (shaders.get(&self.vertex), shaders.get(&self.fragment))
        else {
            return Ok(None);
        };
        let mut spec = PipelineSpec::of(Arc::clone(vertex), Arc::clone(fragment))?;
        pipeline::check_layout(vertex, &self.strides, &self.attributes)?;
        for (at, format) in self.target.colors.iter().enumerate() {
            let channels = super::format::layout(*format as usize).map_or(4, |l| l.channels);
            let need = (1u8 << channels.min(4)) - 1;
            if fragment.writes.get(at).is_none_or(|w| w & need != need) {
                return Err(format!(
                    "its fragment shader does not write all of color attachment {at}"
                ));
            }
        }
        spec.strides.clone_from(&self.strides);
        spec.instanced.clone_from(&self.instanced);
        spec.attributes.clone_from(&self.attributes);
        Ok(Some(spec))
    }
}

/// A file of `lines`, each a [`Recipe::line`].
pub fn file<'a>(lines: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = format!("{HEADER}\n");
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// The recipes of a file, each once, or which line of it is not one.
pub fn parse(text: &str) -> Result<Vec<Recipe>, String> {
    let mut lines = text.lines().enumerate();
    if lines.next().map(|(_, l)| l) != Some(HEADER) {
        return Err(format!("its first line is not {HEADER:?}"));
    }
    let mut recipes = Vec::new();
    let mut seen = HashSet::new();
    for (n, line) in lines {
        if line.is_empty() || !seen.insert(line) {
            continue;
        }
        if recipes.len() >= MAX_RECIPES {
            return Err(format!("it has more than {MAX_RECIPES} pipelines"));
        }
        let recipe = (line.len() <= MAX_LINE)
            .then(|| Recipe::parse(line))
            .flatten()
            .ok_or_else(|| format!("line {} is not a pipeline", n + 1))?;
        recipes.push(recipe);
    }
    Ok(recipes)
}

/// Adds to `shaders` those of a shader bundle's that `recipes` name.
pub fn add_bundle(shaders: &mut Shaders, recipes: &[Recipe], bytes: &[u8]) -> Result<(), String> {
    let named: HashSet<ShaderId> = recipes
        .iter()
        .flat_map(|r| [r.vertex, r.fragment])
        .collect();
    for (_, shader) in super::bundle::parse(bytes)? {
        let id = ShaderId::of(&shader.spirv);
        if named.contains(&id) {
            shaders.entry(id).or_insert_with(|| Arc::new(shader));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn recipe() -> Recipe {
        let spec = pipeline::tests::spec();
        let state = DrawState {
            cull_mode: 2,
            depth_write: true,
            depth_compare: 3,
            stencil_front: StencilFace {
                write_mask: 0x0f,
                ..StencilFace::default()
            },
            ..DrawState::default()
        };
        let target = Target {
            colors: vec![4, 9],
            depth_stencil: Some(7),
            samples: 4,
        };
        Recipe::of(&spec, &state, target)
    }

    fn shaders() -> Shaders {
        let spec = pipeline::tests::spec();
        [spec.vertex, spec.fragment]
            .into_iter()
            .map(|s| (ShaderId::of(&s.spirv), s))
            .collect()
    }

    /// What is written is what is read, with a blend for each attachment
    /// and no stencil mask.
    #[test]
    fn a_recipe_is_read_back_as_it_was_written() {
        let recipe = recipe();
        assert_eq!(recipe.state.blend.len(), 2);
        assert_eq!(recipe.state.stencil_front.write_mask, u32::MAX);
        let text = file([recipe.line().as_str()]);
        assert_eq!(parse(&text).unwrap(), std::slice::from_ref(&recipe));
        // And with nothing in its lists.
        let mut bare = recipe;
        (bare.strides, bare.instanced, bare.attributes) = Default::default();
        bare.target.colors.clear();
        bare.state.blend.clear();
        bare.target.depth_stencil = Some(DEFAULT_DEPTH_STENCIL);
        let line = bare.line();
        assert!(line.contains("depth_stencil=default"), "{line}");
        // Twice in the file, and once read.
        let text = file([line.as_str(), line.as_str()]);
        assert_eq!(parse(&text).unwrap(), [bare]);
    }

    /// The pipeline is the one the application made, and is none where its
    /// shaders are not to be found.
    #[test]
    fn a_recipe_makes_the_pipeline_it_was_of() {
        let recipe = recipe();
        let made = recipe.spec(&shaders()).unwrap();
        assert_eq!(made, Some(pipeline::tests::spec()));
        assert_eq!(recipe.spec(&Shaders::new()).unwrap(), None);
    }

    /// A layout the shader or the device could not read is refused, as it
    /// is of an application.
    #[test]
    fn a_recipe_s_layout_is_checked() {
        let refused = |change: &dyn Fn(&mut Recipe)| {
            let mut r = recipe();
            change(&mut r);
            assert!(r.spec(&shaders()).is_err(), "{r:?}");
        };
        refused(&|r| r.strides[0] = 4096);
        refused(&|r| r.strides[0] = 0);
        refused(&|r| r.strides[0] = 16);
        refused(&|r| r.strides = vec![20; 17]);
        refused(&|r| r.attributes[0].buffer = 1);
        refused(&|r| r.attributes[0].location = 5);
        refused(&|r| r.attributes[0].components = 4);
        refused(&|r| r.attributes[0].scalar = Scalar::Uint);
        refused(&|r| r.attributes[1].offset = u32::MAX);
        refused(&|r| r.attributes[1] = r.attributes[0]);
        refused(&|r| {
            r.attributes.pop();
        });
    }

    /// Anything but a file of recipes is refused whole.
    #[test]
    fn what_is_not_a_recipe_is_refused() {
        let good = recipe().line();
        for bad in [
            good.replace("samples=4", "samples=3"),
            good.replace("samples=4", "samples=4 samples=4"),
            good.replace("depth=1:3", "depth=2:3"),
            good.replace("depth=1:3", "depth=1:3:0"),
            good.replace("colors=4,9", "colors=4"),
            good.replace("colors=4,9", "colors=4,x"),
            good.replace("depth_stencil=7", "depth_stencil=0"),
            good.replace("vertex=", "fragment="),
            "x".repeat(MAX_LINE + 1),
        ] {
            assert_ne!(bad, good);
            let why = parse(&file([good.as_str(), bad.as_str()])).unwrap_err();
            assert_eq!(why, "line 3 is not a pipeline");
        }
        assert!(parse("").is_err());
        assert!(parse(&good).is_err());
        assert_eq!(parse(&file([])).unwrap(), []);
    }
}
