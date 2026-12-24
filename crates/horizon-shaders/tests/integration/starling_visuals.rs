use std::path::Path;

use horizon_shaders::{Macros, Pack, Target, preprocess, translate_composite};
use naga::back::glsl;

#[test]
fn fullscreen_programs_generate_glsl_es() {
    let pack = Pack::open(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/shaderpacks/starling-visuals"),
    )
    .unwrap();
    let mut macros = Macros::standard();
    macros.define_renderer(4);
    horizon_shaders::read_properties(&pack, &mut macros);

    for (name, target) in [("composite", Target::Buffers), ("final", Target::Window)] {
        let program = translate_composite(
            &preprocess(&pack, &format!("{name}.vsh"), &macros),
            &preprocess(&pack, &format!("{name}.fsh"), &macros),
            target,
        )
        .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        for module in [&program.vertex, &program.fragment] {
            let info = naga::valid::Validator::new(Default::default(), Default::default())
                .validate(module)
                .unwrap();
            let entry = &module.entry_points[0];
            let pipeline = glsl::PipelineOptions {
                shader_stage: entry.stage,
                entry_point: entry.name.clone(),
                multiview: None,
            };
            glsl::Writer::new(
                &mut String::new(),
                module,
                &info,
                &glsl::Options {
                    version: glsl::Version::new_gles(310),
                    ..Default::default()
                },
                &pipeline,
                Default::default(),
            )
            .and_then(|mut writer| writer.write())
            .unwrap_or_else(|error| panic!("{name} {:?}: {error}", entry.stage));
        }
    }
}
