//! Draw meshes of triangles.
mod msaa;

use crate::Buffer;
use crate::core::{Point, Rectangle, Size, Transformation, Vector};
use crate::graphics::Antialiasing;
use crate::graphics::mesh::{self, Mesh};
use crate::nudge;

use rustc_hash::FxHashMap;
use std::collections::hash_map;
use std::sync::Arc;

const INITIAL_INDEX_COUNT: usize = 1_000;
const INITIAL_VERTEX_COUNT: usize = 1_000;

pub type Batch = Vec<Item>;

#[derive(Debug)]
pub enum Item {
    Group {
        transformation: Transformation,
        meshes: Vec<Mesh>,
    },
    Cached {
        transformation: Transformation,
        cache: mesh::Cache,
    },
}

#[derive(Debug)]
struct Upload {
    layer: Layer,
    transformation: Transformation,
    version: usize,
    batch: Arc<[Mesh]>,
}

#[derive(Debug, Default)]
pub struct Storage {
    uploads: FxHashMap<mesh::Id, Upload>,
}

impl Storage {
    pub fn new() -> Self {
        Self::default()
    }

    fn get(&self, cache: &mesh::Cache) -> Option<&Upload> {
        if cache.is_empty() {
            return None;
        }

        self.uploads.get(&cache.id())
    }

    fn prepare(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        belt: &mut wgpu::util::StagingBelt,
        solid: &solid::Pipeline,
        gradient: &gradient::Pipeline,
        cache: &mesh::Cache,
        new_transformation: Transformation,
    ) {
        match self.uploads.entry(cache.id()) {
            hash_map::Entry::Occupied(entry) => {
                let upload = entry.into_mut();

                // The same meshes as uploaded: the same version of the very
                // batch, not a clone of the cache holding other meshes.
                let same_meshes =
                    upload.version == cache.version() && Arc::ptr_eq(&upload.batch, cache.batch());

                if same_meshes && upload.transformation != new_transformation {
                    // Only the transformation changed: the indices and the
                    // vertices are the same, only each mesh's uniforms move.
                    if !cache.is_empty() {
                        upload.layer.prepare_uniforms(
                            encoder,
                            belt,
                            cache.batch(),
                            new_transformation,
                        );
                    }

                    upload.transformation = new_transformation;
                } else if !same_meshes || upload.transformation != new_transformation {
                    if !cache.is_empty() {
                        upload.layer.prepare(
                            device,
                            encoder,
                            belt,
                            solid,
                            gradient,
                            cache.batch(),
                            new_transformation,
                        );
                    }

                    upload.batch = cache.batch().clone();
                    upload.version = cache.version();
                    upload.transformation = new_transformation;
                }
            }
            hash_map::Entry::Vacant(entry) => {
                let mut layer = Layer::new(device, solid, gradient);

                layer.prepare(
                    device,
                    encoder,
                    belt,
                    solid,
                    gradient,
                    cache.batch(),
                    new_transformation,
                );

                let _ = entry.insert(Upload {
                    layer,
                    transformation: new_transformation,
                    version: cache.version(),
                    batch: cache.batch().clone(),
                });

                log::debug!(
                    "New mesh upload: {:?} (total: {})",
                    cache.id(),
                    self.uploads.len()
                );
            }
        }
    }

    pub fn trim(&mut self) {
        self.uploads
            .retain(|_id, upload| Arc::strong_count(&upload.batch) > 1);
    }
}

#[derive(Debug, Clone)]
pub struct Pipeline {
    msaa: Option<msaa::Pipeline>,
    solid: solid::Pipeline,
    gradient: gradient::Pipeline,
}

pub struct State {
    msaa: Option<msaa::State>,
    layers: Vec<Layer>,
    prepare_layer: usize,
    storage: Storage,
}

impl State {
    pub fn new(device: &wgpu::Device, pipeline: &Pipeline) -> Self {
        Self {
            msaa: pipeline
                .msaa
                .as_ref()
                .map(|pipeline| msaa::State::new(device, pipeline)),
            layers: Vec::new(),
            prepare_layer: 0,
            storage: Storage::new(),
        }
    }

    pub fn prepare(
        &mut self,
        pipeline: &Pipeline,
        device: &wgpu::Device,
        belt: &mut wgpu::util::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        items: &[Item],
        scale: Transformation,
        target_size: Size<u32>,
    ) {
        let projection =
            if let Some((state, pipeline)) = self.msaa.as_mut().zip(pipeline.msaa.as_ref()) {
                state.prepare(device, encoder, belt, pipeline, target_size) * scale
            } else {
                Transformation::orthographic(target_size.width, target_size.height) * scale
            };

        for item in items {
            match item {
                Item::Group {
                    transformation,
                    meshes,
                } => {
                    if self.layers.len() <= self.prepare_layer {
                        self.layers
                            .push(Layer::new(device, &pipeline.solid, &pipeline.gradient));
                    }

                    let layer = &mut self.layers[self.prepare_layer];
                    layer.prepare(
                        device,
                        encoder,
                        belt,
                        &pipeline.solid,
                        &pipeline.gradient,
                        meshes,
                        projection * *transformation,
                    );

                    self.prepare_layer += 1;
                }
                Item::Cached {
                    transformation,
                    cache,
                } => {
                    self.storage.prepare(
                        device,
                        encoder,
                        belt,
                        &pipeline.solid,
                        &pipeline.gradient,
                        cache,
                        projection * *transformation,
                    );
                }
            }
        }
    }

    pub fn render(
        &mut self,
        pipeline: &Pipeline,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        start: usize,
        batch: &Batch,
        bounds: Rectangle,
        screen_transformation: Transformation,
    ) -> usize {
        let mut layer_count = 0;

        let items = batch.iter().filter_map(|item| match item {
            Item::Group {
                transformation,
                meshes,
            } => {
                let layer = &self.layers[start + layer_count];
                layer_count += 1;

                Some((
                    layer,
                    meshes.as_slice(),
                    screen_transformation * *transformation,
                ))
            }
            Item::Cached {
                transformation,
                cache,
            } => {
                let upload = self.storage.get(cache)?;

                Some((
                    &upload.layer,
                    &upload.batch,
                    screen_transformation * *transformation,
                ))
            }
        });

        render(
            encoder,
            target,
            self.msaa.as_ref().zip(pipeline.msaa.as_ref()),
            &pipeline.solid,
            &pipeline.gradient,
            bounds,
            items,
        );

        layer_count
    }

    pub fn trim(&mut self) {
        self.storage.trim();

        self.prepare_layer = 0;
    }
}

impl Pipeline {
    pub fn new(
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        antialiasing: Option<Antialiasing>,
    ) -> Pipeline {
        Pipeline {
            msaa: antialiasing.map(|a| msaa::Pipeline::new(device, format, a)),
            solid: solid::Pipeline::new(device, format, antialiasing),
            gradient: gradient::Pipeline::new(device, format, antialiasing),
        }
    }
}

fn render<'a>(
    encoder: &mut wgpu::CommandEncoder,
    target: &wgpu::TextureView,
    mut msaa: Option<(&msaa::State, &msaa::Pipeline)>,
    solid: &solid::Pipeline,
    gradient: &gradient::Pipeline,
    bounds: Rectangle,
    group: impl Iterator<Item = (&'a Layer, &'a [Mesh], Transformation)>,
) {
    {
        let mut render_pass = if let Some((_state, pipeline)) = &mut msaa {
            pipeline.render_pass(encoder)
        } else {
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("iced_wgpu.triangle.render_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            })
        };

        for (layer, meshes, transformation) in group {
            layer.render(
                solid,
                gradient,
                meshes,
                bounds,
                transformation,
                &mut render_pass,
            );
        }
    }

    if let Some((state, pipeline)) = msaa {
        state.render(pipeline, encoder, target);
    }
}

#[derive(Debug)]
pub struct Layer {
    index_buffer: Buffer<u32>,
    solid: solid::Layer,
    gradient: gradient::Layer,
}

/// The uniforms of `mesh` drawn under `transformation`: its own
/// transformation after the frame's, moved to the pixel grid its clip bounds
/// snap to. One place, so a full prepare and a uniforms-only one agree.
fn mesh_uniforms(mesh: &Mesh, transformation: Transformation) -> Uniforms {
    let clip_bounds = mesh.clip_bounds() * transformation;
    // Infinite clip bounds have no pixel grid to snap to (upstream #3291).
    let is_finite = [
        clip_bounds.x,
        clip_bounds.y,
        clip_bounds.width,
        clip_bounds.height,
    ]
    .iter()
    .all(|value| value.is_finite());

    let snap_distance = is_finite
        .then(|| nudge::snap(clip_bounds))
        .flatten()
        .map(|snapped_bounds| {
            Point::new(snapped_bounds.x as f32, snapped_bounds.y as f32) - clip_bounds.position()
        })
        .unwrap_or(Vector::ZERO);

    Uniforms::new(
        transformation
            * mesh.transformation()
            * Transformation::translate(snap_distance.x, snap_distance.y),
    )
}

impl Layer {
    fn new(device: &wgpu::Device, solid: &solid::Pipeline, gradient: &gradient::Pipeline) -> Self {
        Self {
            index_buffer: Buffer::new(
                device,
                "iced_wgpu.triangle.index_buffer",
                INITIAL_INDEX_COUNT,
                wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
            ),
            solid: solid::Layer::new(device, &solid.constants_layout),
            gradient: gradient::Layer::new(device, &gradient.constants_layout),
        }
    }

    fn prepare(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        belt: &mut wgpu::util::StagingBelt,
        solid: &solid::Pipeline,
        gradient: &gradient::Pipeline,
        meshes: &[Mesh],
        transformation: Transformation,
    ) {
        // Count the total amount of vertices & indices we need to handle
        let count = mesh::attribute_count_of(meshes);

        // Then we ensure the current attribute buffers are big enough, resizing if necessary.
        // We are not currently using the return value of these functions as we have no system in
        // place to calculate mesh diff, or to know whether or not that would be more performant for
        // the majority of use cases. Therefore we will write GPU data every frame (for now).
        let _ = self.index_buffer.resize(device, count.indices);
        let _ = self.solid.vertices.resize(device, count.solid_vertices);
        let _ = self
            .gradient
            .vertices
            .resize(device, count.gradient_vertices);

        if self.solid.uniforms.resize(device, count.solids) {
            self.solid.constants =
                solid::Layer::bind_group(device, &self.solid.uniforms.raw, &solid.constants_layout);
        }

        if self.gradient.uniforms.resize(device, count.gradients) {
            self.gradient.constants = gradient::Layer::bind_group(
                device,
                &self.gradient.uniforms.raw,
                &gradient.constants_layout,
            );
        }

        let mut solid_vertex_offset = 0;
        let mut solid_uniform_offset = 0;
        let mut gradient_vertex_offset = 0;
        let mut gradient_uniform_offset = 0;
        let mut index_offset = 0;

        for mesh in meshes {
            let uniforms = mesh_uniforms(mesh, transformation);

            let indices = mesh.indices();

            index_offset += self
                .index_buffer
                .write(encoder, belt, index_offset, indices);

            match mesh {
                Mesh::Solid { buffers, .. } => {
                    solid_vertex_offset += self.solid.vertices.write(
                        encoder,
                        belt,
                        solid_vertex_offset,
                        &buffers.vertices,
                    );

                    solid_uniform_offset +=
                        self.solid
                            .uniforms
                            .write(encoder, belt, solid_uniform_offset, &[uniforms]);
                }
                Mesh::Gradient { buffers, .. } => {
                    gradient_vertex_offset += self.gradient.vertices.write(
                        encoder,
                        belt,
                        gradient_vertex_offset,
                        &buffers.vertices,
                    );

                    gradient_uniform_offset += self.gradient.uniforms.write(
                        encoder,
                        belt,
                        gradient_uniform_offset,
                        &[uniforms],
                    );
                }
            }
        }
    }

    /// Rewrites only the uniforms of `meshes`, the same meshes the layer was
    /// last prepared with, for a new `transformation`. Their indices and
    /// vertices do not depend on it, so they stay as they were uploaded.
    fn prepare_uniforms(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        belt: &mut wgpu::util::StagingBelt,
        meshes: &[Mesh],
        transformation: Transformation,
    ) {
        let mut solid_uniform_offset = 0;
        let mut gradient_uniform_offset = 0;

        for mesh in meshes {
            let uniforms = mesh_uniforms(mesh, transformation);

            match mesh {
                Mesh::Solid { .. } => {
                    solid_uniform_offset +=
                        self.solid
                            .uniforms
                            .write(encoder, belt, solid_uniform_offset, &[uniforms]);
                }
                Mesh::Gradient { .. } => {
                    gradient_uniform_offset += self.gradient.uniforms.write(
                        encoder,
                        belt,
                        gradient_uniform_offset,
                        &[uniforms],
                    );
                }
            }
        }
    }

    fn render<'a>(
        &'a self,
        solid: &'a solid::Pipeline,
        gradient: &'a gradient::Pipeline,
        meshes: &[Mesh],
        bounds: Rectangle,
        transformation: Transformation,
        render_pass: &mut wgpu::RenderPass<'a>,
    ) {
        let mut num_solids = 0;
        let mut num_gradients = 0;
        let mut solid_offset = 0;
        let mut gradient_offset = 0;
        let mut index_offset = 0;
        let mut last_is_solid = None;

        for mesh in meshes {
            let Some(clip_bounds) = bounds
                .intersection(&(mesh.clip_bounds() * transformation))
                .and_then(nudge::snap)
            else {
                match mesh {
                    Mesh::Solid { buffers, .. } => {
                        solid_offset += buffers.vertices.len();
                        num_solids += 1;
                    }
                    Mesh::Gradient { buffers, .. } => {
                        gradient_offset += buffers.vertices.len();
                        num_gradients += 1;
                    }
                }
                index_offset += mesh.indices().len();
                continue;
            };

            render_pass.set_scissor_rect(
                clip_bounds.x,
                clip_bounds.y,
                clip_bounds.width,
                clip_bounds.height,
            );

            match mesh {
                Mesh::Solid { buffers, .. } => {
                    if !last_is_solid.unwrap_or(false) {
                        render_pass.set_pipeline(&solid.pipeline);

                        last_is_solid = Some(true);
                    }

                    render_pass.set_bind_group(
                        0,
                        &self.solid.constants,
                        &[(num_solids * std::mem::size_of::<Uniforms>()) as u32],
                    );

                    render_pass.set_vertex_buffer(
                        0,
                        self.solid
                            .vertices
                            .range(solid_offset, solid_offset + buffers.vertices.len()),
                    );

                    num_solids += 1;
                    solid_offset += buffers.vertices.len();
                }
                Mesh::Gradient { buffers, .. } => {
                    if last_is_solid.unwrap_or(true) {
                        render_pass.set_pipeline(&gradient.pipeline);

                        last_is_solid = Some(false);
                    }

                    render_pass.set_bind_group(
                        0,
                        &self.gradient.constants,
                        &[(num_gradients * std::mem::size_of::<Uniforms>()) as u32],
                    );

                    render_pass.set_vertex_buffer(
                        0,
                        self.gradient
                            .vertices
                            .range(gradient_offset, gradient_offset + buffers.vertices.len()),
                    );

                    num_gradients += 1;
                    gradient_offset += buffers.vertices.len();
                }
            };

            render_pass.set_index_buffer(
                self.index_buffer
                    .range(index_offset, index_offset + mesh.indices().len()),
                wgpu::IndexFormat::Uint32,
            );

            render_pass.draw_indexed(0..mesh.indices().len() as u32, 0, 0..1);

            index_offset += mesh.indices().len();
        }
    }
}

fn fragment_target(texture_format: wgpu::TextureFormat) -> wgpu::ColorTargetState {
    wgpu::ColorTargetState {
        format: texture_format,
        blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
        write_mask: wgpu::ColorWrites::ALL,
    }
}

fn primitive_state() -> wgpu::PrimitiveState {
    wgpu::PrimitiveState {
        topology: wgpu::PrimitiveTopology::TriangleList,
        front_face: wgpu::FrontFace::Cw,
        ..Default::default()
    }
}

fn multisample_state(antialiasing: Option<Antialiasing>) -> wgpu::MultisampleState {
    wgpu::MultisampleState {
        count: antialiasing.map(Antialiasing::sample_count).unwrap_or(1),
        mask: !0,
        alpha_to_coverage_enabled: false,
    }
}

#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub struct Uniforms {
    transform: [f32; 16],
    /// Uniform values must be 256-aligned;
    /// see: [`wgpu::Limits`] `min_uniform_buffer_offset_alignment`.
    _padding: [f32; 48],
}

impl Uniforms {
    pub fn new(transform: Transformation) -> Self {
        Self {
            transform: transform.into(),
            _padding: [0.0; 48],
        }
    }

    pub fn entry() -> wgpu::BindGroupLayoutEntry {
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<Self>() as u64),
            },
            count: None,
        }
    }

    pub fn min_size() -> Option<wgpu::BufferSize> {
        wgpu::BufferSize::new(std::mem::size_of::<Self>() as u64)
    }
}

mod solid {
    use crate::Buffer;
    use crate::graphics::Antialiasing;
    use crate::graphics::mesh;
    use crate::triangle;

    #[derive(Debug, Clone)]
    pub struct Pipeline {
        pub pipeline: wgpu::RenderPipeline,
        pub constants_layout: wgpu::BindGroupLayout,
    }

    #[derive(Debug)]
    pub struct Layer {
        pub vertices: Buffer<mesh::SolidVertex2D>,
        pub uniforms: Buffer<triangle::Uniforms>,
        pub constants: wgpu::BindGroup,
    }

    impl Layer {
        pub fn new(device: &wgpu::Device, constants_layout: &wgpu::BindGroupLayout) -> Self {
            let vertices = Buffer::new(
                device,
                "iced_wgpu.triangle.solid.vertex_buffer",
                triangle::INITIAL_VERTEX_COUNT,
                wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            );

            let uniforms = Buffer::new(
                device,
                "iced_wgpu.triangle.solid.uniforms",
                1,
                wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            );

            let constants = Self::bind_group(device, &uniforms.raw, constants_layout);

            Self {
                vertices,
                uniforms,
                constants,
            }
        }

        pub fn bind_group(
            device: &wgpu::Device,
            buffer: &wgpu::Buffer,
            layout: &wgpu::BindGroupLayout,
        ) -> wgpu::BindGroup {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("iced_wgpu.triangle.solid.bind_group"),
                layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset: 0,
                        size: triangle::Uniforms::min_size(),
                    }),
                }],
            })
        }
    }

    impl Pipeline {
        pub fn new(
            device: &wgpu::Device,
            format: wgpu::TextureFormat,
            antialiasing: Option<Antialiasing>,
        ) -> Self {
            let constants_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("iced_wgpu.triangle.solid.bind_group_layout"),
                    entries: &[triangle::Uniforms::entry()],
                });

            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("iced_wgpu.triangle.solid.pipeline_layout"),
                bind_group_layouts: &[Some(&constants_layout)],
                immediate_size: 0,
            });

            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("iced_wgpu.triangle.solid.shader"),
                source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(concat!(
                    include_str!("shader/triangle.wgsl"),
                    "\n",
                    include_str!("shader/triangle/solid.wgsl"),
                    "\n",
                    include_str!("shader/color.wgsl"),
                ))),
            });

            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("iced_wgpu::triangle::solid pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("solid_vs_main"),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<mesh::SolidVertex2D>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array!(
                            // Position
                            0 => Float32x2,
                            // Color
                            1 => Float32x4,
                        ),
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("solid_fs_main"),
                    targets: &[Some(triangle::fragment_target(format))],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: triangle::primitive_state(),
                depth_stencil: None,
                multisample: triangle::multisample_state(antialiasing),
                multiview_mask: None,
                cache: None,
            });

            Self {
                pipeline,
                constants_layout,
            }
        }
    }
}

mod gradient {
    use crate::Buffer;
    use crate::graphics::Antialiasing;
    use crate::graphics::mesh;
    use crate::triangle;

    #[derive(Debug, Clone)]
    pub struct Pipeline {
        pub pipeline: wgpu::RenderPipeline,
        pub constants_layout: wgpu::BindGroupLayout,
    }

    #[derive(Debug)]
    pub struct Layer {
        pub vertices: Buffer<mesh::GradientVertex2D>,
        pub uniforms: Buffer<triangle::Uniforms>,
        pub constants: wgpu::BindGroup,
    }

    impl Layer {
        pub fn new(device: &wgpu::Device, constants_layout: &wgpu::BindGroupLayout) -> Self {
            let vertices = Buffer::new(
                device,
                "iced_wgpu.triangle.gradient.vertex_buffer",
                triangle::INITIAL_VERTEX_COUNT,
                wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            );

            let uniforms = Buffer::new(
                device,
                "iced_wgpu.triangle.gradient.uniforms",
                1,
                wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            );

            let constants = Self::bind_group(device, &uniforms.raw, constants_layout);

            Self {
                vertices,
                uniforms,
                constants,
            }
        }

        pub fn bind_group(
            device: &wgpu::Device,
            uniform_buffer: &wgpu::Buffer,
            layout: &wgpu::BindGroupLayout,
        ) -> wgpu::BindGroup {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("iced_wgpu.triangle.gradient.bind_group"),
                layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: uniform_buffer,
                        offset: 0,
                        size: triangle::Uniforms::min_size(),
                    }),
                }],
            })
        }
    }

    impl Pipeline {
        pub fn new(
            device: &wgpu::Device,
            format: wgpu::TextureFormat,
            antialiasing: Option<Antialiasing>,
        ) -> Self {
            let constants_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("iced_wgpu.triangle.gradient.bind_group_layout"),
                    entries: &[triangle::Uniforms::entry()],
                });

            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("iced_wgpu.triangle.gradient.pipeline_layout"),
                bind_group_layouts: &[Some(&constants_layout)],
                immediate_size: 0,
            });

            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("iced_wgpu.triangle.gradient.shader"),
                source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(concat!(
                    include_str!("shader/triangle.wgsl"),
                    "\n",
                    include_str!("shader/triangle/gradient.wgsl"),
                    "\n",
                    include_str!("shader/color.wgsl"),
                    "\n",
                    include_str!("shader/color/linear_rgb.wgsl")
                ))),
            });

            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("iced_wgpu.triangle.gradient.pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("gradient_vs_main"),
                    buffers: &[Some(wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<mesh::GradientVertex2D>() as u64,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &wgpu::vertex_attr_array!(
                            // Position
                            0 => Float32x2,
                            // Colors 1-2
                            1 => Uint32x4,
                            // Colors 3-4
                            2 => Uint32x4,
                            // Colors 5-6
                            3 => Uint32x4,
                            // Colors 7-8
                            4 => Uint32x4,
                            // Offsets
                            5 => Uint32x4,
                            // Direction
                            6 => Float32x4
                        ),
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("gradient_fs_main"),
                    targets: &[Some(triangle::fragment_target(format))],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                primitive: triangle::primitive_state(),
                depth_stencil: None,
                multisample: triangle::multisample_state(antialiasing),
                multiview_mask: None,
                cache: None,
            });

            Self {
                pipeline,
                constants_layout,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::core::renderer::{self, Renderer as _};
    use crate::core::{Color, Rectangle, Size, Transformation};
    use crate::graphics::color;
    use crate::graphics::mesh::{Indexed, Mesh, Renderer as _, SolidVertex2D};

    /// Upstream #3291: a mesh with infinite clip bounds got NaN clip bounds
    /// and snap distance, so it was not drawn at all.
    #[test]
    fn a_mesh_with_infinite_clip_bounds_is_drawn() {
        let Some(mut renderer) = headless() else {
            return;
        };

        renderer.reset(Rectangle::with_size(Size::new(100.0, 100.0)));

        let green = color::pack(Color::from_rgb(0.0, 1.0, 0.0));
        let vertex = |x, y| SolidVertex2D {
            position: [x, y],
            color: green,
        };

        renderer.draw_mesh(Mesh::Solid {
            buffers: Indexed {
                vertices: vec![
                    vertex(0.0, 0.0),
                    vertex(100.0, 0.0),
                    vertex(100.0, 100.0),
                    vertex(0.0, 100.0),
                ],
                indices: vec![0, 1, 2, 0, 2, 3],
            },
            transformation: Transformation::IDENTITY,
            clip_bounds: Rectangle::INFINITE,
        });

        let pixels = renderer.screenshot(
            &crate::graphics::Viewport::with_physical_size(
                Size::new(100, 100),
                renderer::Scale {
                    window: 1.0,
                    application: 1.0,
                },
            ),
            Color::TRANSPARENT,
        );
        let i = (50 * 100 + 50) * 4;

        assert_eq!(&pixels[i..i + 4], &[0, 255, 0, 255]);
    }

    /// Solid meshes with finite and with infinite clip bounds and a gradient
    /// mesh, so the snap and the running uniform offsets of both kinds count.
    fn meshes() -> std::sync::Arc<[Mesh]> {
        use crate::core::Point;
        use crate::graphics::gradient::Linear;
        use crate::graphics::mesh::GradientVertex2D;

        let solid = |x: f32, rgb: [f32; 3], clip_bounds| {
            let color = color::pack(Color::from_rgb(rgb[0], rgb[1], rgb[2]));
            let vertex = |dx: f32, dy: f32| SolidVertex2D {
                position: [x + dx, 10.0 + dy],
                color,
            };
            Mesh::Solid {
                buffers: Indexed {
                    vertices: vec![
                        vertex(0.0, 0.0),
                        vertex(20.5, 0.0),
                        vertex(20.5, 30.25),
                        vertex(0.0, 30.25),
                    ],
                    indices: vec![0, 1, 2, 0, 2, 3],
                },
                transformation: Transformation::translate(0.5, 0.25),
                clip_bounds,
            }
        };
        let gradient = Linear::new(Point::new(70.0, 10.0), Point::new(95.0, 40.0))
            .add_stop(0.0, Color::from_rgb(1.0, 0.0, 1.0))
            .add_stop(1.0, Color::from_rgb(0.0, 1.0, 1.0))
            .pack();
        let corner = |x, y| GradientVertex2D {
            position: [x, y],
            gradient,
        };
        let shaded = Mesh::Gradient {
            buffers: Indexed {
                vertices: vec![
                    corner(70.0, 10.0),
                    corner(95.0, 10.0),
                    corner(95.0, 40.0),
                    corner(70.0, 40.0),
                ],
                indices: vec![0, 1, 2, 0, 2, 3],
            },
            transformation: Transformation::IDENTITY,
            clip_bounds: Rectangle::new(Point::new(68.3, 8.7), Size::new(30.0, 34.0)),
        };
        vec![
            solid(
                5.0,
                [1.0, 0.0, 0.0],
                Rectangle::new(Point::new(3.6, 8.2), Size::new(26.0, 36.0)),
            ),
            shaded,
            solid(38.0, [0.0, 0.0, 1.0], Rectangle::INFINITE),
        ]
        .into()
    }

    fn headless() -> Option<crate::Renderer> {
        let renderer =
            futures::executor::block_on(<crate::Renderer as crate::renderer::Headless>::new(
                renderer::Settings::default(),
                None,
            ));
        if renderer.is_none() {
            assert!(
                std::env::var_os("ICED_REQUIRE_GPU_TESTS").is_none(),
                "no GPU adapter available, but ICED_REQUIRE_GPU_TESTS is set"
            );
            eprintln!("SKIPPED: no GPU adapter available");
        }
        renderer
    }

    /// One frame of `cache` under `transformation`: its picture.
    fn frame(
        renderer: &mut crate::Renderer,
        cache: &crate::graphics::mesh::Cache,
        transformation: Transformation,
    ) -> Vec<u8> {
        renderer.reset(Rectangle::with_size(Size::new(120.0, 80.0)));
        renderer.with_transformation(transformation, |renderer| {
            renderer.draw_mesh_cache(cache.clone());
        });
        renderer.screenshot(
            &crate::graphics::Viewport::with_physical_size(
                Size::new(120, 80),
                renderer::Scale {
                    window: 1.0,
                    application: 1.0,
                },
            ),
            Color::BLACK,
        )
    }

    /// A cached mesh whose transformation alone changes gets its uniforms
    /// rewritten and nothing else: the picture is the one a full upload
    /// under the new transformation draws, and no index or vertex is sent.
    #[test]
    fn a_moved_cache_rewrites_only_its_uniforms() {
        let (Some(mut moved), Some(mut fresh)) = (headless(), headless()) else {
            return;
        };
        let cache = crate::graphics::mesh::Cache::new(meshes());
        let a = Transformation::translate(3.25, -2.5);
        let b = Transformation::translate(-7.75, 11.5) * Transformation::scale(1.25);

        let _ = frame(&mut moved, &cache, a);
        let _ = crate::buffer::upload_stats::take();
        let picture = frame(&mut moved, &cache, b);
        let written = crate::buffer::upload_stats::take();

        let full = frame(&mut fresh, &crate::graphics::mesh::Cache::new(meshes()), b);
        assert!(
            picture == full,
            "a uniforms-only frame draws what a full upload draws"
        );
        assert_ne!(
            picture,
            frame(&mut fresh, &cache, a),
            "the transformation shows"
        );

        let uniform = std::mem::size_of::<super::Uniforms>() as u64;
        let of = |label| written.get(label).copied().unwrap_or(0);
        assert_eq!(of("iced_wgpu.triangle.index_buffer"), 0, "{written:?}");
        assert_eq!(
            of("iced_wgpu.triangle.solid.vertex_buffer"),
            0,
            "{written:?}"
        );
        assert_eq!(
            of("iced_wgpu.triangle.gradient.vertex_buffer"),
            0,
            "{written:?}"
        );
        assert_eq!(
            of("iced_wgpu.triangle.solid.uniforms"),
            2 * uniform,
            "{written:?}"
        );
        assert_eq!(
            of("iced_wgpu.triangle.gradient.uniforms"),
            uniform,
            "{written:?}"
        );
    }

    /// A cache whose content changed is uploaded whole, as before.
    #[test]
    fn a_changed_cache_is_uploaded_whole() {
        let Some(mut renderer) = headless() else {
            return;
        };
        let mut cache = crate::graphics::mesh::Cache::new(meshes());
        let _ = frame(&mut renderer, &cache, Transformation::IDENTITY);
        cache.update(meshes());
        let _ = crate::buffer::upload_stats::take();
        // A new version under a new transformation: everything again.
        let _ = frame(&mut renderer, &cache, Transformation::translate(4.0, 2.5));
        let written = crate::buffer::upload_stats::take();

        let of = |label| written.get(label).copied().unwrap_or(0);
        assert_eq!(of("iced_wgpu.triangle.index_buffer"), 18 * 4, "{written:?}");
        assert_eq!(
            of("iced_wgpu.triangle.solid.vertex_buffer"),
            8 * std::mem::size_of::<SolidVertex2D>() as u64,
            "{written:?}"
        );
        assert!(
            of("iced_wgpu.triangle.gradient.vertex_buffer") > 0,
            "{written:?}"
        );
    }

    /// Two caches with one id and version but other meshes, such as clones
    /// of one cache updated apart: the second is drawn with its own meshes,
    /// not the first one's under its transformation.
    #[test]
    fn a_cache_with_other_meshes_under_the_same_id_is_uploaded_whole() {
        let (Some(mut moved), Some(mut fresh)) = (headless(), headless()) else {
            return;
        };
        let first = crate::graphics::mesh::Cache::new(meshes());
        let mut other = first.clone();
        other.update(std::sync::Arc::from(&meshes()[..2]));
        let mut first = first;
        first.update(meshes());
        assert_eq!((first.id(), first.version()), (other.id(), other.version()));

        let b = Transformation::translate(-7.75, 11.5);
        let _ = frame(&mut moved, &first, Transformation::IDENTITY);
        let _ = crate::buffer::upload_stats::take();
        let picture = frame(&mut moved, &other, b);
        let written = crate::buffer::upload_stats::take();

        let expected = frame(
            &mut fresh,
            &crate::graphics::mesh::Cache::new(other.batch().clone()),
            b,
        );
        assert!(picture == expected, "the other meshes are drawn");
        let of = |label| written.get(label).copied().unwrap_or(0);
        assert!(of("iced_wgpu.triangle.index_buffer") > 0, "{written:?}");
    }
}
