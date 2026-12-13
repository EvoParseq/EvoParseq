//! Offline synthetic image readback only. No stream, credentials or user pixels.
#[path = "../../shared/src/video_format.rs"]
mod video_format;
#[path = "../src/video_layout.rs"]
mod video_layout;
#[path = "../src/video_planes.rs"]
mod video_planes;
#[path = "../../ci-tests/video_reference.rs"]
mod video_reference;
use ash::vk;
use std::{sync::Arc, time::Duration};
use wgpu::util::DeviceExt;

struct Image {
    raw: ash::Device,
    image: vk::Image,
    memory: vk::DeviceMemory,
    _device: wgpu::Device,
}
impl Drop for Image {
    fn drop(&mut self) {
        unsafe {
            self.raw.destroy_image(self.image, None);
            self.raw.free_memory(self.memory, None);
        }
    }
}

struct Upload {
    raw: ash::Device,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
}
impl Drop for Upload {
    fn drop(&mut self) {
        unsafe {
            self.raw.destroy_buffer(self.buffer, None);
            self.raw.free_memory(self.memory, None);
        }
    }
}

#[test]
#[ignore = "required separately in CI with the isolated Mesa software Vulkan driver"]
fn linux_original_444_planes_render_the_shared_shader_without_an_intermediate_image() {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..Default::default()
        });
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                force_fallback_adapter: true,
                ..Default::default()
            })
            .await
            .unwrap();
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                required_features: wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
                ..Default::default()
            })
            .await
            .unwrap();
        for ten_bit in [false, true] {
            for full_range in [false, true] {
                for frame in 0..3 {
                    unsafe {
                        exercise(
                            &device,
                            &queue,
                            video_reference::Case::moving(frame, true, ten_bit, full_range),
                        );
                    }
                }
            }
        }
        for full_range in [false, true] {
            unsafe {
                exercise(
                    &device,
                    &queue,
                    video_reference::Case::ramp(true, full_range),
                );
            }
        }
    });
}

unsafe fn exercise(device: &wgpu::Device, queue: &wgpu::Queue, case: video_reference::Case) {
    let ten_bit = case.ten_bit;
    let output_format = if ten_bit {
        wgpu::TextureFormat::Rgba16Float
    } else {
        wgpu::TextureFormat::Rgba8Unorm
    };
    let pitch = (case.width * if ten_bit { 8 } else { 4 }).div_ceil(256) * 256;
    let hal = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }.unwrap();
    let raw = hal.raw_device().clone();
    let gpu = hal.raw_physical_device();
    let instance = hal.shared_instance().raw_instance();
    let properties = unsafe { instance.get_physical_device_memory_properties(gpu) };
    let family = hal.queue_family_index();
    let raw_queue = hal.raw_queue();
    drop(hal);
    let pixel = if ten_bit {
        vk::Format::G10X6_B10X6_R10X6_3PLANE_444_UNORM_3PACK16
    } else {
        vk::Format::G8_B8_R8_3PLANE_444_UNORM
    };
    let image = unsafe {
        raw.create_image(
            &vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(pixel)
                .flags(vk::ImageCreateFlags::MUTABLE_FORMAT)
                .extent(vk::Extent3D {
                    width: case.width,
                    height: case.height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(2)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST),
            None,
        )
    }
    .unwrap();
    let requirement = unsafe { raw.get_image_memory_requirements(image) };
    let index = properties
        .memory_types_as_slice()
        .iter()
        .enumerate()
        .find(|(i, m)| {
            requirement.memory_type_bits & (1 << i) != 0
                && m.property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        })
        .unwrap()
        .0 as u32;
    let memory = unsafe {
        raw.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(requirement.size)
                .memory_type_index(index),
            None,
        )
    }
    .unwrap();
    unsafe { raw.bind_image_memory(image, memory, 0) }.unwrap();
    let owner = Arc::new(Image {
        raw: raw.clone(),
        image,
        memory,
        _device: device.clone(),
    });
    let weak = Arc::downgrade(&owner);
    // The unused layer stays black. Only the selected layer contains the
    // shared moving colour pattern or the 1024-level ten-bit ramp.
    let mut bytes = Vec::new();
    for channel in 0..3 {
        let plane = case.plane(channel).unwrap();
        bytes.resize(bytes.len() + plane.len(), 0);
        bytes.extend_from_slice(&plane);
    }
    // The pinned HAL has no public raw-buffer accessor. Keep this synthetic
    // upload entirely in documented Vulkan APIs instead of exposing internals.
    let buffer = unsafe {
        raw.create_buffer(
            &vk::BufferCreateInfo::default()
                .size(bytes.len() as u64)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC),
            None,
        )
    }
    .unwrap();
    let mut native_input = Upload {
        raw: raw.clone(),
        buffer,
        memory: vk::DeviceMemory::null(),
    };
    let requirement = unsafe { raw.get_buffer_memory_requirements(buffer) };
    let index = properties
        .memory_types_as_slice()
        .iter()
        .enumerate()
        .find(|(i, m)| {
            requirement.memory_type_bits & (1 << i) != 0
                && m.property_flags.contains(
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )
        })
        .unwrap()
        .0 as u32;
    native_input.memory = unsafe {
        raw.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(requirement.size)
                .memory_type_index(index),
            None,
        )
    }
    .unwrap();
    unsafe {
        raw.bind_buffer_memory(buffer, native_input.memory, 0)
            .unwrap();
        let mapped = raw
            .map_memory(
                native_input.memory,
                0,
                bytes.len() as u64,
                vk::MemoryMapFlags::empty(),
            )
            .unwrap();
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), mapped.cast(), bytes.len());
        raw.unmap_memory(native_input.memory);
    }
    let pool = unsafe {
        raw.create_command_pool(
            &vk::CommandPoolCreateInfo::default().queue_family_index(family),
            None,
        )
    }
    .unwrap();
    let command = unsafe {
        raw.allocate_command_buffers(
            &vk::CommandBufferAllocateInfo::default()
                .command_pool(pool)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1),
        )
    }
    .unwrap()[0];
    let range = vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(2);
    let barrier = vk::ImageMemoryBarrier::default()
        .image(image)
        .subresource_range(range)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .old_layout(vk::ImageLayout::UNDEFINED)
        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
    unsafe {
        raw.begin_command_buffer(command, &vk::CommandBufferBeginInfo::default())
            .unwrap();
        raw.cmd_pipeline_barrier(
            command,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        );
        let regions: Vec<_> = [
            vk::ImageAspectFlags::PLANE_0,
            vk::ImageAspectFlags::PLANE_1,
            vk::ImageAspectFlags::PLANE_2,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, plane)| {
            vk::BufferImageCopy::default()
                .buffer_offset(
                    (i as u64
                        * u64::from(case.width)
                        * u64::from(case.height)
                        * 2
                        * if ten_bit { 2 } else { 1 }),
                )
                .image_subresource(
                    vk::ImageSubresourceLayers::default()
                        .aspect_mask(plane)
                        .layer_count(2),
                )
                .image_extent(vk::Extent3D {
                    width: case.width,
                    height: case.height,
                    depth: 1,
                })
        })
        .collect();
        raw.cmd_copy_buffer_to_image(
            command,
            buffer,
            image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &regions,
        );
        let ready = vk::ImageMemoryBarrier {
            old_layout: vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            new_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            src_access_mask: vk::AccessFlags::TRANSFER_WRITE,
            dst_access_mask: vk::AccessFlags::SHADER_READ,
            ..barrier
        };
        raw.cmd_pipeline_barrier(
            command,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[ready],
        );
        raw.end_command_buffer(command).unwrap();
        raw.queue_submit(
            raw_queue,
            &[vk::SubmitInfo::default().command_buffers(&[command])],
            vk::Fence::null(),
        )
        .unwrap();
        raw.queue_wait_idle(raw_queue).unwrap();
        raw.destroy_command_pool(pool, None);
    }
    drop(native_input);
    let size = wgpu::Extent3d {
        width: case.width,
        height: case.height,
        depth_or_array_layers: 2,
    };
    let planes =
        unsafe { video_planes::borrow_444(device, image, size, ten_bit, owner.clone()) }.unwrap();
    drop(owner);
    assert!(weak.upgrade().is_some());
    let views = video_planes::views(
        [&planes[0], &planes[1], &planes[2]],
        video_format::Format {
            full_chroma: true,
            ten_bit,
        },
        1,
    );
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("Production YUV shader, synthetic inputs"),
        source: wgpu::ShaderSource::Wgsl(include_str!("../src/video_vulkan/present.wgsl").into()),
    });
    let layout = video_planes::layout(device);
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[&layout],
        push_constant_ranges: &[],
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vertex"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fragment"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: output_format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview: None,
        cache: None,
    });
    let values = video_layout::presentation(
        video_format::Format {
            full_chroma: true,
            ten_bit,
        },
        (case.width, case.height),
        (case.width, case.height),
        [0; 4],
        case.full_range,
        false,
        0,
    );
    let constants: Vec<_> = values.into_iter().flat_map(f32::to_ne_bytes).collect();
    let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: None,
        contents: &constants,
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let sampler = device.create_sampler(&Default::default());
    let bindings = video_planes::bindings(device, &layout, views.each_ref(), &sampler, &uniform);
    let output = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: case.width,
            height: case.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: output_format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let output_view = output.create_view(&Default::default());
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Offline synthetic readback only"),
        size: u64::from(pitch) * u64::from(case.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.transition_resources(
        std::iter::empty(),
        planes.iter().map(|texture| wgpu::TextureTransition {
            texture,
            selector: None,
            state: wgpu::TextureUses::RESOURCE,
        }),
    );
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &output_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        pass.draw(0..3, 0..1);
    }
    encoder.copy_texture_to_buffer(
        output.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(pitch),
                rows_per_image: None,
            },
        },
        wgpu::Extent3d {
            width: case.width,
            height: case.height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);
    let (tx, rx) = std::sync::mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
    device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(10)),
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    let result = readback.slice(..).get_mapped_range();
    let report = if ten_bit {
        case.rgba16f(&result, pitch as usize)
    } else {
        case.rgba8(&result, pitch as usize, false)
    }
    .unwrap();
    assert_eq!(report.mismatches, 0, "{case:?}: {report:?}");
    assert_eq!(report.pixels, (case.width * case.height) as usize);
    if case.width == 1024 {
        assert_eq!(report.capture_bits, 16);
        assert!(
            report.distinct_red > 256,
            "Ten-bit conversion collapsed to eight bits: {report:?}"
        );
    }
    drop(result);
    readback.unmap();
    drop(bindings);
    drop(views);
    drop(planes);
    device
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(10)),
        })
        .unwrap();
    assert!(
        weak.upgrade().is_none(),
        "Native image lease must retire after the final plane and submission"
    );
}
