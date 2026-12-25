//! Starling's part of tests.rs, out of Sunrise's file (tools/starling/move_out.py): what Starling
//! adds there lives here, so a sync with Sunrise meets only the `mod` line.
#![allow(clippy::wildcard_imports)]

#[allow(unused_imports)]
use super::*;
// The device's Starling checks live in gfx/device/starling.rs since the move out of Sunrise's files.
use crate::gfx::device::{compute_blackens_sprites, renders_depth, rogue_vulkan_crashes};

/// PowerVR's OpenGL ES turned the terrain black at the first animated sprite (#1382).
#[test]
fn powervr_opengl_animates_its_sprites_on_the_cpu() {
    use wgpu::Backend;
    assert!(compute_blackens_sprites(
        Backend::Gl,
        "PowerVR Rogue GE8320"
    ));
    assert!(compute_blackens_sprites(
        Backend::Gl,
        "PowerVR Rogue GE8300"
    ));
    assert!(!compute_blackens_sprites(
        Backend::Vulkan,
        "PowerVR BXM-8-256"
    ));
    assert!(!compute_blackens_sprites(Backend::Gl, "Mali-G57 MC2"));
    assert!(!compute_blackens_sprites(Backend::Gl, "Adreno (TM) 610"));
}

/// The adapter a graphics card reports, with the fields these gates read its own.
fn info(name: &str, vendor: u32, backend: wgpu::Backend) -> wgpu::AdapterInfo {
    wgpu::AdapterInfo {
        name: name.into(),
        vendor,
        device: 0,
        device_type: wgpu::DeviceType::IntegratedGpu,
        device_pci_bus_id: String::new(),
        driver: String::new(),
        driver_info: String::new(),
        backend,
        subgroup_min_size: 0,
        subgroup_max_size: 0,
        transient_saves_memory: None,
        limit_bucket: None,
    }
}

/// PowerVR's OpenGL ES (what `rogue_vulkan_crashes` leaves on GL with Auto) draws vanilla terrain
/// flat: its Android frames have no indirect multi-draw, so a per-section frame is a draw call per
/// section. Its Vulkan and the B-Series stay what they were.
#[test]
pub(super) fn powervr_draws_flat_on_its_opengl_es() {
    use super::super::flat::{for_vanilla, is_powervr_gl, is_powervr_vulkan};
    let mut powervr = info("PowerVR Rogue GE8320", 0x1010, wgpu::Backend::Gl);
    assert!(is_powervr_gl(&powervr));
    assert!(for_vanilla(&powervr));
    // The B-Series, and a Rogue whose name wgpu could not read: the vendor id still says.
    powervr.name = "PowerVR B-Series BXM-8-256".into();
    assert!(is_powervr_gl(&powervr));
    powervr.name = "Imagination Technologies".into();
    assert!(is_powervr_gl(&powervr));
    // PowerVR's Vulkan is `is_powervr_vulkan`'s, not this one's.
    powervr.name = "PowerVR Rogue GE8320".into();
    powervr.backend = wgpu::Backend::Vulkan;
    assert!(!is_powervr_gl(&powervr));
    assert!(is_powervr_vulkan(&powervr));
    // Another tiled GPU on GL keeps its per-section draws: a Mali was measured even, and an
    // Adreno is `adreno_vulkan`'s behind Vulkan.
    powervr.backend = wgpu::Backend::Gl;
    powervr.name = "Mali-G57 MC2".into();
    powervr.vendor = 0x13b5;
    assert!(!is_powervr_gl(&powervr));
    assert!(!for_vanilla(&powervr));
    powervr.name = "Adreno (TM) 610".into();
    powervr.vendor = 0x5143;
    assert!(!is_powervr_gl(&powervr));
    assert!(!for_vanilla(&powervr));
}

/// The two solid passes on PowerVR's OpenGL ES follow flat draws (`splits_solid`): a per-section
/// frame there is a call a section, which is what made the second pass worth nothing on the
/// Mali-G57, while a flat frame's pass is a run or two a page.
#[test]
pub(super) fn powervr_takes_two_solid_passes_only_with_flat_draws() {
    use super::super::splits_solid;
    let powervr = info("PowerVR Rogue GE8320", 0x1010, wgpu::Backend::Gl);
    assert!(splits_solid(&powervr, true), "flat frames take both passes");
    assert!(
        !splits_solid(&powervr, false),
        "per-section frames keep their single pass"
    );
    // Unchanged elsewhere: Metal takes both passes either way, and a GPU whose discard costs it no
    // hidden surface removal takes none.
    let metal = info("Apple M4 Pro", 0, wgpu::Backend::Metal);
    assert!(splits_solid(&metal, true) && splits_solid(&metal, false));
    // Adreno's Vulkan is `adreno_vulkan`'s, which holds behind Android's Vulkan alone
    // (`cfg!(target_os = "android")`): on the test machine it answers no either way.
    let adreno = info("Adreno (TM) 710", 0x5143, wgpu::Backend::Vulkan);
    let android = cfg!(target_os = "android");
    assert_eq!(splits_solid(&adreno, true), android);
    assert_eq!(splits_solid(&adreno, false), android);
    for (name, vendor, backend) in [
        ("NVIDIA GeForce RTX 4070", 0x10de, wgpu::Backend::Vulkan),
        ("PowerVR B-Series BXM-8-256", 0x1010, wgpu::Backend::Vulkan),
        ("Mali-G57 MC2", 0x13b5, wgpu::Backend::Gl),
    ] {
        let gpu = info(name, vendor, backend);
        assert!(!splits_solid(&gpu, true) && !splits_solid(&gpu, false), "{name}");
    }
}

/// Two solid passes take the CPU's lists apart by part, so GPU culling's own draws of whole
/// sections cannot share them: `SUNRISE_FLAT_DRAWS=0` leaves `flat` unbuilt on a Metal, and the
/// flat test alone (`flat_min_sections`, None there) used to offer it anyway, against
/// `draw_frame`'s `!(split_solid && gpu_frame)`.
#[test]
pub(super) fn two_solid_passes_keep_gpu_culling_away() {
    use super::super::gpu_culling::supported;
    // A device with everything else GPU culling asks of it, so each case says which check holds
    // it away.
    let offered = |info: &wgpu::AdapterInfo, multi_draw: bool, flat_min_sections| {
        supported(
            info,
            wgpu::Features::MULTI_DRAW_INDIRECT_COUNT,
            wgpu::DownlevelFlags::COMPUTE_SHADERS,
            &wgpu::Limits {
                max_storage_buffers_per_shader_stage: 8,
                ..Default::default()
            },
            multi_draw,
            flat_min_sections,
        )
    };
    let metal = info("Apple M4 Pro", 0, wgpu::Backend::Metal);
    // Flat draws off: no flat target at all, which is where the hole was.
    assert!(!offered(&metal, true, None));
    // And with them on (`min_sections` 0, Metal's): the flat test held it away before.
    assert!(!offered(&metal, true, Some(0)));
    assert!(!offered(&metal, false, None), "no multi-draw");
    // One solid pass: the offer is the rest of the device's, unchanged.
    let nvidia = info("NVIDIA GeForce RTX 4070", 0x10de, wgpu::Backend::Vulkan);
    assert!(offered(&nvidia, true, None));
    assert!(offered(&nvidia, true, Some(usize::MAX)));
    // Vanilla frames that draw flat copy the CPU's lists: the flat test still holds there.
    assert!(!offered(&nvidia, true, Some(512)));
    assert!(!offered(&nvidia, false, None));
    // PowerVR's OpenGL ES draws flat at any count, so its frames are not GPU culling's.
    let powervr = info("PowerVR Rogue GE8320", 0x1010, wgpu::Backend::Gl);
    assert!(!offered(&powervr, true, Some(0)));
}

/// PowerVR's OpenGL ES takes the late sky as Android's Vulkan GPUs do: a tiled GPU shades no
/// fragment the solid terrain covers, and its sky is drawn after it in the same pass. Not measured
/// on a PowerVR; the Adreno 710's numbers stand in for it.
#[test]
pub(super) fn powervr_opengl_takes_the_late_sky() {
    use super::super::late_sky::wanted;
    let powervr = info("PowerVR Rogue GE8320", 0x1010, wgpu::Backend::Gl);
    assert!(wanted(&powervr));
    // Its Vulkan is `wanted`'s only behind Android's Vulkan, as every other GPU's is.
    let b_series = info("PowerVR B-Series BXM-8-256", 0x1010, wgpu::Backend::Vulkan);
    assert_eq!(wanted(&b_series), cfg!(target_os = "android"));
    // Another GPU on GL keeps the usual order.
    let mali = info("Mali-G57 MC2", 0x13b5, wgpu::Backend::Gl);
    assert!(!wanted(&mali));
}

#[test]
pub(super) fn a_clamped_shadow_view_keeps_what_lies_toward_the_light() {
    use glam::{Mat4, Vec3};
    // The shadow camera with the sun overhead: 128 blocks up, 256 deep (wgpu depth).
    let view = Mat4::look_to_rh(Vec3::new(0.0, 128.0, 0.0), Vec3::NEG_Y, Vec3::Z);
    let cull = Mat4::orthographic_rh(-64.0, 64.0, -64.0, 64.0, 0.05, 256.0) * view;
    let above = (Vec3::new(-8.0, 200.0, -8.0), Vec3::new(8.0, 216.0, 8.0));
    assert!(!super::super::light_frustum(cull, false).intersects(above.0, above.1));
    assert!(super::super::light_frustum(cull, true).intersects(above.0, above.1));
    // Still bounded across the light's rays.
    let beside = (Vec3::new(100.0, 0.0, 0.0), Vec3::new(116.0, 16.0, 16.0));
    assert!(!super::super::light_frustum(cull, true).intersects(beside.0, beside.1));
}

/// Adreno 506's Vulkan can't draw into Depth32Float (#395): such an adapter is skipped, so
/// the next backend (OpenGL ES) opens instead of a pipeline failing at startup.
#[test]
pub(super) fn an_adapter_that_cannot_draw_into_depth32float_is_skipped() {
    use wgpu::{TextureFormatFeatureFlags, TextureFormatFeatures, TextureUsages};
    let features = |allowed_usages| TextureFormatFeatures {
        allowed_usages,
        flags: TextureFormatFeatureFlags::empty(),
    };
    assert!(renders_depth(features(
        TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING
    )));
    assert!(!renders_depth(features(
        TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_SRC
    )));
}

/// PowerVR Rogue starts on OpenGL ES with Auto; the B-Series keeps Vulkan (#381).
#[test]
pub(super) fn auto_leaves_vulkan_on_powervr_rogue_only() {
    assert!(rogue_vulkan_crashes("PowerVR Rogue GE8320"));
    assert!(rogue_vulkan_crashes("PowerVR Rogue GE8322"));
    assert!(
        !rogue_vulkan_crashes("PowerVR BXM-8-256"),
        "the B-Series keeps Vulkan"
    );
    assert!(!rogue_vulkan_crashes("Mali-G57 MC2"));
    assert!(!rogue_vulkan_crashes("Adreno (TM) 610"));
}
