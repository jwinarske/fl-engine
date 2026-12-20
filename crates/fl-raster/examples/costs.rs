//! TEMPORARY: what putting a picture on the device and building a pipeline
//! cost, step by step. Not for merging. `costs FILE`: run twice, the first
//! with no FILE, which keeps the pipelines the second takes up.
use std::time::Instant;

use emblema::{
    BackendPreference, Context, Extent2D, Image, MaterialVariant, PixelFormat, ShaderVariant,
};

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

fn main() {
    let path = std::env::args_os()
        .nth(1)
        .expect("a file for the pipelines");
    let t = Instant::now();
    let mut ctx = Context::new(BackendPreference::Vulkan).unwrap();
    println!("context {:.1}", ms(t));

    let Context::Vulkan(vk) = &mut ctx else {
        panic!("not Vulkan")
    };
    let t = Instant::now();
    let kept = std::fs::read(&path).ok();
    let took = kept.as_ref().map(|d| vk.load_pipeline_cache(d).unwrap());
    println!(
        "pipelines kept: {:?} bytes, taken {took:?}, {:.1}",
        kept.map(|d| d.len()),
        ms(t)
    );
    for format in [PixelFormat::Bgra8Unorm, PixelFormat::Rgba8Unorm] {
        let before = vk.pipeline_count();
        let t = Instant::now();
        vk.prepare_pipelines(format, 4).unwrap();
        println!(
            "{format:?} core, gradient and masks: {} pipelines {:.1}",
            vk.pipeline_count() - before,
            ms(t)
        );
        for material in [MaterialVariant::Shape, MaterialVariant::Image] {
            let before = vk.pipeline_count();
            let t = Instant::now();
            let variant = ShaderVariant {
                material,
                ..ShaderVariant::CORE
            };
            vk.prepare_variant(format, 4, variant).unwrap();
            println!(
                "{format:?} {material:?}: {} pipelines {:.1}",
                vk.pipeline_count() - before,
                ms(t)
            );
        }
    }
    std::fs::write(&path, vk.pipeline_cache_data().unwrap()).unwrap();

    println!("\nuploads, ms: MiB, create, copied and recorded, submitted and waited, both again at once as now, destroy");
    for round in 0..3 {
        for (w, h) in [(512, 512), (1280, 1024), (2048, 1536), (2560, 2048)] {
            let size = Extent2D::new(w, h);
            let pixels = vec![round as u8 * 40 + 9; (w * h * 4) as usize];
            let t = Instant::now();
            let mut image = ctx
                .create_mipmapped_image(size, PixelFormat::Rgba8Unorm)
                .unwrap();
            let create = ms(t);
            let (Context::Vulkan(vk), Image::Vulkan(texture)) = (&mut ctx, &mut image) else {
                panic!("not Vulkan")
            };
            let t = Instant::now();
            vk.record_write_texture(texture, &pixels).unwrap();
            let record = ms(t);
            let t = Instant::now();
            vk.finish_recorded().unwrap();
            let wait = ms(t);
            let t = Instant::now();
            vk.write_texture(texture, &pixels).unwrap();
            let both = ms(t);
            let t = Instant::now();
            ctx.destroy_image(image);
            println!(
                "{round} {:5.1} {create:6.2} {record:6.2} {wait:6.2} {both:6.2} {:6.2}",
                (w * h * 4) as f64 / 1048576.0,
                ms(t)
            );
        }
    }
}
