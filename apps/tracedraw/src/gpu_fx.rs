//! Drop shadows blurred on the graphics card (Options > General, "Blur
//! shadows on the graphics card"). The page is drawn on the CPU; with the
//! option on and the window drawn on a graphics card, the blur of a large
//! drop shadow shown on screen, the slowest step of drawing it, goes to
//! the card as a compute shader. The shader adds up the same pixels and
//! rounds as the CPU does, so the screen shows exactly the pixels an
//! export (always drawn on the CPU) holds. Whatever the card cannot do (a
//! layer larger than it takes, a lost device, a driver error) falls back
//! to the CPU. See docs/behavior/gpu-effects.md.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use eframe::wgpu;

/// Pixels each workgroup works on along a row or a column.
const TILE: u32 = 256;
/// The widest radius the shader takes (the renderer asks at most 110).
const MAX_RADIUS: u32 = 128;
/// Pixels a workgroup keeps in shared memory (`cache` in the shader): a
/// tile and the widest radius either side.
const CACHE: u32 = TILE + 2 * MAX_RADIUS;
/// Keep at most 12 MiB across the three pixel buffers. Larger draws use
/// a temporary set and do not leave it on the card between frames.
const MAX_CACHED_BUFFER_BYTES: u64 = 4 << 20;

/// One pass of the box blur: each pixel of row (or column) `o` the
/// average, rounded to the nearest level, of the `2r + 1` pixels about it, the edge
/// pixels repeated, as `tracedraw_render::box_blur_passes` works it out.
/// A workgroup first reads its tile and `r` pixels either side into
/// shared memory.
const SHADER: &str = r#"
struct Params { w: u32, h: u32, r: u32, horizontal: u32 }
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var<storage, read> src: array<u32>;
@group(0) @binding(2) var<storage, read_write> dst: array<u32>;

const TILE: u32 = 256u;
var<workgroup> cache: array<vec4<u32>, 512>;

fn unpack(v: u32) -> vec4<u32> {
    return vec4<u32>(v & 255u, (v >> 8u) & 255u, (v >> 16u) & 255u, v >> 24u);
}

fn index(o: u32, i: u32) -> u32 {
    if (p.horizontal == 1u) {
        return o * p.w + i;
    }
    return i * p.w + o;
}

@compute @workgroup_size(256)
fn main(@builtin(workgroup_id) wg: vec3<u32>, @builtin(local_invocation_index) li: u32) {
    let inner = select(p.h, p.w, p.horizontal == 1u);
    let o = wg.y;
    let start = wg.x * TILE;
    let n = TILE + 2u * p.r;
    for (var k = li; k < n; k += TILE) {
        let j = i32(start) + i32(k) - i32(p.r);
        let c = u32(clamp(j, 0, i32(inner) - 1));
        cache[k] = unpack(src[index(o, c)]);
    }
    workgroupBarrier();
    let i = start + li;
    if (i >= inner) {
        return;
    }
    var acc = vec4<u32>(0u);
    for (var k = 0u; k <= 2u * p.r; k++) {
        acc += cache[li + k];
    }
    let span = 2u * p.r + 1u;
    let q = (acc + vec4<u32>(span / 2u)) / vec4<u32>(span);
    dst[index(o, i)] = q.x | (q.y << 8u) | (q.z << 16u) | (q.w << 24u);
}
"#;

/// The box blur of the graphics card the window is drawn on.
pub struct GpuBlur {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    /// Whether Options asks for it; read at every blur.
    enabled: AtomicBool,
    /// Set once the card failed: the CPU blurs from then on.
    broken: AtomicBool,
    /// One blur may use the buffers and map the readback at a time.
    buffers: Mutex<Option<BlurBuffers>>,
    /// Disabling the option can happen while a worker holds the buffers.
    release_pending: AtomicBool,
}

struct BlurBuffers {
    capacity: u64,
    a: wgpu::Buffer,
    readback: wgpu::Buffer,
    horizontal: wgpu::Buffer,
    vertical: wgpu::Buffer,
    // Keep both ping-pong allocations alive through submission and readback.
    _b: wgpu::Buffer,
    groups: [wgpu::BindGroup; 2],
}

impl BlurBuffers {
    fn new(
        d: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        capacity: u64,
        data: &[u8],
        params: [[u8; 16]; 2],
    ) -> Option<Self> {
        use wgpu::BufferUsages as Usage;
        let initialized = |label, size, contents: &[u8], usage| {
            let buffer = d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label), size, usage, mapped_at_creation: true,
            });
            match buffer.slice(..contents.len() as u64).get_mapped_range_mut() {
                Ok(mut view) => view.copy_from_slice(contents),
                Err(e) => {
                    #[cfg(test)]
                    eprintln!("initial shadow mapping {label} failed: {e:?}");
                    log::warn!("initial shadow mapping {label} failed: {e:?}");
                    return None;
                }
            }
            buffer.unmap();
            Some(buffer)
        };

        let buffer = |label, size, usage| {
            d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        // Initialize all three inputs before their first dispatch. The
        // entire allocation is mapped, only the active RGBA prefix is used.
        let a = initialized(
            "shadow blur a", capacity, data,
            Usage::STORAGE | Usage::COPY_SRC | Usage::COPY_DST,
        )?;
        let b = buffer("shadow blur b", capacity, Usage::STORAGE);
        let readback = buffer("shadow blur read", capacity, Usage::MAP_READ | Usage::COPY_DST);
        let [h, v] = params;
        let horizontal = initialized("shadow blur horizontal", 16, &h, Usage::UNIFORM | Usage::COPY_DST)?;
        let vertical = initialized("shadow blur vertical", 16, &v, Usage::UNIFORM | Usage::COPY_DST)?;
        let group = |params: &wgpu::Buffer, from: &wgpu::Buffer, to: &wgpu::Buffer| {
            d.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("shadow blur"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: params.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: from.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: to.as_entire_binding(),
                    },
                ],
            })
        };
        let groups = [group(&horizontal, &a, &b), group(&vertical, &b, &a)];
        Some(Self {
            capacity,
            a,
            readback,
            horizontal,
            vertical,
            _b: b,
            groups,
        })
    }
}

fn cached_capacity(size: u64, limits: &wgpu::Limits) -> Option<u64> {
    let limit = limits
        .max_storage_buffer_binding_size
        .min(limits.max_buffer_size)
        .min(MAX_CACHED_BUFFER_BYTES);
    let limit = limit / 4 * 4;
    (size > 0 && size <= limit && size.is_multiple_of(4)).then(|| size.next_power_of_two().min(limit))
}

fn blur_params(w: u32, h: u32, radius: u32, horizontal: u32) -> [u8; 16] {
    let mut bytes = [0; 16];
    for (out, word) in bytes.chunks_exact_mut(4).zip([w, h, radius, horizontal]) {
        out.copy_from_slice(&word.to_le_bytes());
    }
    bytes
}

/// Whether a device with `limits` can run the blur's compute shader: two
/// storage buffers in the compute stage, workgroups of a whole tile and
/// the shared memory a tile reads into. An adapter without compute
/// shaders (an older card on OpenGL) reports these as zero, and making
/// the shader's layout on it is an error that stops the program (#2568).
fn limits_allow(limits: &wgpu::Limits) -> bool {
    limits.max_storage_buffers_per_shader_stage >= 2
        && limits.max_compute_workgroup_size_x >= TILE
        && limits.max_compute_invocations_per_workgroup >= TILE
        && limits.max_compute_workgroup_storage_size >= CACHE * 16
        && limits.max_compute_workgroups_per_dimension >= 1
}

impl GpuBlur {
    /// The blur on `device`, `None` when the device cannot run its
    /// shader or the shader cannot be made.
    pub fn new(device: wgpu::Device, queue: wgpu::Queue) -> Option<GpuBlur> {
        if !limits_allow(&device.limits()) {
            return None;
        }
        let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("shadow blur"),
                source: wgpu::ShaderSource::Wgsl(SHADER.into()),
            });
            let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty,
                count: None,
            };
            let storage = |read_only| wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only },
                has_dynamic_offset: false,
                min_binding_size: None,
            };
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("shadow blur"),
                entries: &[
                    entry(
                        0,
                        wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                    ),
                    entry(1, storage(true)),
                    entry(2, storage(false)),
                ],
            });
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("shadow blur"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
            let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("shadow blur"),
                layout: Some(&pl),
                module: &module,
                entry_point: Some("main"),
                compilation_options: Default::default(),
                cache: None,
            });
            (pipeline, layout)
        }));
        let (pipeline, layout) = made.ok()?;
        Some(GpuBlur {
            device,
            queue,
            pipeline,
            layout,
            enabled: AtomicBool::new(false),
            broken: AtomicBool::new(false),
            buffers: Mutex::new(None),
            release_pending: AtomicBool::new(false),
        })
    }

    fn set_enabled(&self, enabled: bool) {
        let was_enabled = self.enabled.swap(enabled, Ordering::AcqRel);
        if !enabled {
            if was_enabled {
                self.release_pending.store(true, Ordering::Release);
            }
            self.try_release_buffers();
        }
    }

    fn try_release_buffers(&self) {
        if !self.release_pending.load(Ordering::Acquire) || self.enabled.load(Ordering::Acquire) {
            return;
        }
        // Retry on the next call when a blur still owns the workspace.
        if let Ok(mut buffers) = self.buffers.try_lock() {
            if !self.enabled.load(Ordering::Acquire) {
                self.discard_buffers(&mut buffers);
            }
        }
    }

    fn discard_buffers(&self, buffers: &mut Option<BlurBuffers>) {
        *buffers = None;
        self.release_pending.store(false, Ordering::Release);
    }

    /// Whether a layer `w` x `h` blurred with `radius` fits the card.
    fn fits(&self, w: u32, h: u32, radius: u32, bytes: u64) -> bool {
        let limits = self.device.limits();
        let groups = limits.max_compute_workgroups_per_dimension;
        w > 0
            && h > 0
            && radius <= MAX_RADIUS
            && bytes <= limits.max_storage_buffer_binding_size
            && bytes <= limits.max_buffer_size
            && w.div_ceil(TILE).max(h.div_ceil(TILE)) <= groups
            && w.max(h) <= groups
    }

    /// Dispatch the blur and copy the validated readback into the layer.
    /// Record the copy before unmapping, so a cleanup failure cannot
    /// cause this already blurred layer to be blurred again on the CPU.
    fn run(
        &self,
        cached: &mut Option<BlurBuffers>,
        data: &mut [u8],
        size: [u32; 2],
        radius: u32,
        passes: u32,
        copied: &mut bool,
    ) -> Option<()> {
        let [w, h] = size;
        let d = &self.device;
        // An error of the card here makes this blur fail, so the CPU does
        // it, instead of reaching the window's handler (#5429).
        let validation = d.push_error_scope(wgpu::ErrorFilter::Validation);
        let memory = d.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let bytes = data.len() as u64;
        let params = [blur_params(w, h, radius, 1), blur_params(w, h, radius, 0)];
        let temporary;
        let buffers = if let Some(capacity) = cached_capacity(bytes, &d.limits()) {
            if cached.as_ref().is_some_and(|b| b.capacity < bytes) {
                *cached = None;
            }
            if let Some(b) = cached.as_ref() {
                let [horizontal, vertical] = &params;
                self.queue.write_buffer(&b.a, 0, data);
                self.queue.write_buffer(&b.horizontal, 0, horizontal);
                self.queue.write_buffer(&b.vertical, 0, vertical);
            } else {
                *cached = BlurBuffers::new(d, &self.layout, capacity, data, params);
            }
            cached.as_ref()
        } else {
            *cached = None;
            temporary = BlurBuffers::new(d, &self.layout, bytes, data, params);
            temporary.as_ref()
        };
        let Some(buffers) = buffers else {
            let _ = [memory, validation].map(|g| pollster::block_on(g.pop()));
            return None;
        };
        let mut enc = d.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("shadow blur"),
        });
        {
            let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("shadow blur"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            for _ in 0..passes {
                pass.set_bind_group(0, &buffers.groups[0], &[]);
                pass.dispatch_workgroups(w.div_ceil(TILE), h, 1);
                pass.set_bind_group(0, &buffers.groups[1], &[]);
                pass.dispatch_workgroups(h.div_ceil(TILE), w, 1);
            }
        }
        enc.copy_buffer_to_buffer(&buffers.a, 0, &buffers.readback, 0, bytes);
        // Register readback on the submission that writes it. A fast adapter
        // may otherwise retire the submission before mapping is requested.
        let (tx, rx) = std::sync::mpsc::channel();
        enc.map_buffer_on_submit(&buffers.readback, wgpu::MapMode::Read, ..bytes, move |r| {
            let _ = tx.send(r.is_ok());
        });
        let index = self.queue.submit([enc.finish()]);
        let failed = [memory, validation].map(|g| pollster::block_on(g.pop()));
        if let Some(e) = failed.iter().flatten().next() {
            #[cfg(test)]
            eprintln!("shadow dispatch {w}x{h} failed: {e}");
            log::warn!("the graphics card could not blur a shadow: {e}");
            return None;
        }
        // Keep cleanup errors local too, including a device loss while
        // cancelling a map that timed out.
        let validation = d.push_error_scope(wgpu::ErrorFilter::Validation);
        let memory = d.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let read = buffers.readback.slice(..bytes);
        // Software DX12 on Windows CI may JIT the first dispatch under load.
        // Keep the interactive deadline unchanged in the application.
        let timeout = std::time::Duration::from_secs(if cfg!(test) { 60 } else { 5 });
        let started = web_time::Instant::now();
        let poll = d.poll(wgpu::PollType::Wait {
            submission_index: Some(index),
            timeout: Some(timeout),
        });
        let waited = poll.is_ok();
        let mapped = if waited {
            rx.recv_timeout(timeout.saturating_sub(started.elapsed())).ok()
        } else {
            rx.try_recv().ok()
        };
        // A completed mapping is sufficient even if the device poll timed
        // out concurrently. Never use an unmapped or partial result.
        if mapped == Some(true) && matches!(&poll, Ok(_) | Err(wgpu::PollError::Timeout)) {
            match read.get_mapped_range() {
                Ok(out) if out.len() == data.len() => {
                    data.copy_from_slice(&out);
                    *copied = true;
                }
                Ok(out) => log::warn!("shadow readback size {} expected {bytes}", out.len()),
                Err(e) => {
                    #[cfg(test)]
                    eprintln!("shadow readback range failed: {e:?}");
                    log::warn!("shadow readback range failed: {e:?}");
                }
            }
        }
        #[cfg(test)]
        if !*copied {
            eprintln!("shadow readback {w}x{h} poll={poll:?} mapped={mapped:?}");
        }
        if mapped != Some(false) {
            // The mapped view above has dropped. On a timeout with no
            // callback yet, unmapping cancels the outstanding request.
            buffers.readback.unmap();
        }
        let failed = [memory, validation].map(|g| pollster::block_on(g.pop()));
        #[cfg(test)]
        if let Some(error) = failed.iter().flatten().next() {
            eprintln!("shadow mapping or cleanup failed: {error}");
        }
        (*copied && failed.iter().all(Option::is_none)).then_some(())
    }
}

impl tracedraw_render::accel::BlurAccelerator for GpuBlur {
    fn box_blur(&self, data: &mut [u8], w: u32, h: u32, radius: u32, passes: u32) -> bool {
        let bytes = data.len() as u64;
        if !self.enabled.load(Ordering::Acquire)
            || self.broken.load(Ordering::Relaxed)
            || (u64::from(w) * u64::from(h)).checked_mul(4) != Some(bytes)
            || !self.fits(w, h, radius, bytes)
        {
            return false;
        }
        // Let other render workers keep going on the CPU instead of
        // queuing behind this readback.
        let Ok(mut buffers) = self.buffers.try_lock() else {
            return false;
        };
        if !self.enabled.load(Ordering::Acquire) || self.broken.load(Ordering::Relaxed) {
            self.discard_buffers(&mut buffers);
            return false;
        }
        let mut copied = false;
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run(&mut buffers, data, [w, h], radius, passes, &mut copied)
        }));
        if !matches!(done, Ok(Some(()))) {
            log::warn!("the graphics card could not blur a shadow; the CPU blurs from now on");
            self.broken.store(true, Ordering::Relaxed);
            self.discard_buffers(&mut buffers);
        }
        drop(buffers);
        self.try_release_buffers();
        copied
    }
}

static BLUR: OnceLock<Arc<GpuBlur>> = OnceLock::new();

/// Make the blur on the graphics card the window is drawn on and hand it
/// to the renderer. Only for a window drawn on a graphics card: on the
/// software adapter the "card" is the CPU itself.
pub fn install(device: &wgpu::Device, queue: &wgpu::Queue) {
    if BLUR.get().is_some() {
        return;
    }
    let Some(blur) = GpuBlur::new(device.clone(), queue.clone()) else {
        log::info!("the graphics card cannot blur shadows; they are blurred on the CPU");
        return;
    };
    let blur = Arc::new(blur);
    if BLUR.set(blur.clone()).is_ok() {
        tracedraw_render::accel::set_blur_accelerator(Some(blur));
        log::info!("shadows can be blurred on the graphics card");
    }
}

/// Follow Options: blur on the card or not. Cheap; called every frame.
/// While Help > Benchmark compares the card with the processor
/// ([`force`]), its choice wins.
pub fn set_enabled(on: bool) {
    if let Some(b) = BLUR.get() {
        let on = match FORCED.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => on,
        };
        b.set_enabled(on);
    }
}

/// 0: Options decides; 1: never on the card; 2: always on it.
static FORCED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Help > Benchmark: blur on the card (`Some(true)`), on the processor
/// (`Some(false)`), or as Options says again (`None`), from now on.
pub fn force(on: Option<bool>) {
    FORCED.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
    if let (Some(b), Some(on)) = (BLUR.get(), on) {
        b.set_enabled(on);
    }
}

/// Whether the card is there to blur shadows (the window is drawn on a
/// graphics card and the shader was made).
pub fn available() -> bool {
    BLUR.get()
        .is_some_and(|b| !b.broken.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_render::accel::BlurAccelerator as _;

    /// A device on any Vulkan, Metal or Direct3D 12 adapter, a CPU one
    /// such as lavapipe included (a test machine often has no graphics
    /// card); `None` when there is none.
    fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        desc.backends = wgpu::Backends::PRIMARY;
        let instance = wgpu::Instance::new(desc);
        let options = wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        };
        let adapter = pollster::block_on(instance.request_adapter(&options)).ok()?;
        eprintln!("shadow test adapter {:?}", adapter.get_info());
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).ok()
    }

    /// A device that takes no storage buffers in a compute shader, as an
    /// older card on OpenGL, is left alone: no layout is asked of it, so
    /// the program starts and the CPU blurs (#2568).
    #[test]
    fn a_card_without_compute_shaders_is_not_asked() {
        assert!(limits_allow(&wgpu::Limits::default()));
        assert!(!limits_allow(&wgpu::Limits::downlevel_webgl2_defaults()));
        let none = wgpu::Limits {
            max_storage_buffers_per_shader_stage: 0,
            ..wgpu::Limits::default()
        };
        assert!(!limits_allow(&none));
        let small = wgpu::Limits {
            max_compute_workgroup_size_x: 128,
            ..wgpu::Limits::default()
        };
        assert!(!limits_allow(&small));
        // The shader's shared memory is the size checked.
        assert!(SHADER.contains(&format!("array<vec4<u32>, {CACHE}>")));
    }

    #[test]
    fn retained_buffer_capacity_respects_the_budget_and_device_limits() {
        let limits = wgpu::Limits::default();
        assert_eq!(cached_capacity(1028, &limits), Some(2048));
        assert_eq!(cached_capacity(0, &limits), None);
        assert_eq!(cached_capacity(1027, &limits), None);
        for size in [301 * 257 * 4, 300 * 300 * 4] {
            assert_eq!(cached_capacity(size, &limits), Some(524288));
        }
        assert_eq!(
            cached_capacity(MAX_CACHED_BUFFER_BYTES, &limits),
            Some(MAX_CACHED_BUFFER_BYTES)
        );
        assert_eq!(cached_capacity(MAX_CACHED_BUFFER_BYTES + 4, &limits), None);

        let limits = wgpu::Limits {
            max_buffer_size: 1003,
            max_storage_buffer_binding_size: 1010,
            ..limits
        };
        assert_eq!(cached_capacity(996, &limits), Some(1000));
        assert_eq!(cached_capacity(1000, &limits), Some(1000));
        assert_eq!(cached_capacity(1004, &limits), None);
    }

    /// The same on a real device opened with such limits: no blur is
    /// made, and nothing is asked of the device that it refuses.
    #[test]
    fn a_device_opened_without_storage_buffers_gives_no_blur() {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        desc.backends = wgpu::Backends::PRIMARY;
        let instance = wgpu::Instance::new(desc);
        let Ok(adapter) =
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
        else {
            eprintln!("no wgpu adapter; skipped");
            return;
        };
        let mut limits = wgpu::Limits::downlevel_defaults();
        limits.max_storage_buffers_per_shader_stage = 0;
        let Ok((device, queue)) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                required_limits: limits,
                ..Default::default()
            }))
        else {
            eprintln!("no device with these limits; skipped");
            return;
        };
        let failed = std::sync::Arc::new(AtomicBool::new(false));
        let seen = failed.clone();
        device.on_uncaptured_error(std::sync::Arc::new(move |_| {
            seen.store(true, Ordering::Relaxed);
        }));
        assert!(GpuBlur::new(device.clone(), queue).is_none());
        let _ = device.poll(wgpu::PollType::Poll);
        assert!(!failed.load(Ordering::Relaxed), "the device was asked");
    }

    /// A layer like a shadow's: a soft-edged silhouette in white.
    fn layer(w: u32, h: u32) -> tiny_skia::Pixmap {
        let mut pm = tiny_skia::Pixmap::new(w, h).expect("pixmap");
        let mut pb = tiny_skia::PathBuilder::new();
        pb.push_circle(w as f32 * 0.4, h as f32 * 0.5, h as f32 * 0.3);
        pb.push_rect(
            tiny_skia::Rect::from_xywh(w as f32 * 0.55, 10.0, 60.0, h as f32 * 0.7).expect("rect"),
        );
        let path = pb.finish().expect("path");
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(255, 255, 255, 200);
        pm.fill_path(
            &path,
            &paint,
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
        pm
    }

    /// The card's blur gives exactly the CPU's pixels, for the three
    /// passes of an ordinary shadow and the one wide pass of an even
    /// feather, on layers whose sides are not multiples of the tile.
    /// Skipped on a machine where wgpu finds no adapter at all.
    #[test]
    fn the_card_blurs_exactly_as_the_cpu() {
        let Some((device, queue)) = device() else {
            eprintln!("no wgpu adapter; skipped");
            return;
        };
        let blur = GpuBlur::new(device, queue).expect("shader");
        blur.enabled.store(true, Ordering::Relaxed);
        let mut allocated = None;
        for (w, h, r, passes) in [
            (301, 257, 4, 3),
            // Same allocation, different strides and parameters.
            (300, 300, 4, 3),
            (301, 257, 1, 1),
            (640, 300, 64, 3),
            (300, 513, 110, 1),
            (517, 260, 1, 3),
            (640, 300, 18, 1),
        ] {
            let mut cpu = layer(w, h);
            let mut gpu = cpu.clone();
            tracedraw_render::box_blur_passes(&mut cpu, r as i32, passes as usize);
            assert!(
                blur.box_blur(gpu.data_mut(), w, h, r, passes),
                "{w}x{h} r{r}"
            );
            assert!(cpu.data() == gpu.data(), "{w}x{h} r{r} x{passes} differs");
            let buffers = blur.buffers.lock().expect("blur buffers");
            let b = buffers.as_ref().expect("retained buffers");
            if let Some((capacity, storage)) = &allocated {
                if *capacity >= gpu.data().len() as u64 {
                    assert_eq!(storage, &b.a, "sufficient storage should be reused");
                }
            }
            allocated = Some((b.capacity, b.a.clone()));
        }
    }

    /// Off in Options, too wide or the wrong size: the card declines and
    /// the layer is left as it was for the CPU.
    #[test]
    fn the_card_declines_what_it_should_not_do() {
        let Some((device, queue)) = device() else {
            return;
        };
        let blur = GpuBlur::new(device, queue).expect("shader");
        let mut pm = layer(300, 300);
        let before = pm.clone();
        assert!(!blur.box_blur(pm.data_mut(), 300, 300, 4, 3), "off");
        blur.enabled.store(true, Ordering::Relaxed);
        assert!(!blur.box_blur(pm.data_mut(), 300, 300, MAX_RADIUS + 1, 1));
        assert!(!blur.box_blur(pm.data_mut(), 300, 299, 4, 3));
        let _busy = blur.buffers.lock().expect("blur buffers");
        assert!(!blur.box_blur(pm.data_mut(), 300, 300, 4, 3), "already in use");
        assert!(pm.data() == before.data());
    }

    #[test]
    fn disabling_the_accelerator_drops_the_retained_workspace_without_waiting() {
        let Some((device, queue)) = device() else {
            return;
        };
        let blur = GpuBlur::new(device, queue).expect("shader");
        let mut pm = layer(300, 300);
        blur.set_enabled(true);
        assert!(blur.box_blur(pm.data_mut(), 300, 300, 4, 3));
        {
            let busy = blur.buffers.lock().expect("blur buffers");
            blur.set_enabled(false);
            assert!(busy.is_some(), "the active worker still owns the buffers");
            assert!(blur.release_pending.load(Ordering::Acquire));
        }
        blur.set_enabled(false);
        assert!(blur.buffers.lock().expect("blur buffers").is_none());
        assert!(!blur.release_pending.load(Ordering::Acquire));
        blur.set_enabled(true);
        assert!(blur.box_blur(pm.data_mut(), 300, 300, 4, 3));
        blur.set_enabled(false);
        assert!(blur.buffers.lock().expect("blur buffers").is_none());
    }

    /// The whole page drawn as the canvas draws it, with shadows blurred
    /// by the card and by the processor: written as PNG files to
    /// `$TRACEDRAW_COMPARE` with the time each took, and checked pixel
    /// for pixel. Run with `cargo test -p tracedraw --release --lib
    /// gpu_fx::tests::compare -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn compare_a_page_of_shadows() {
        use tracedraw_core::geometry::{Rect, Size, Vec2};
        use tracedraw_core::{Color, Document, Fill, Shape, ShapeKind};
        let Some((device, queue)) = device() else {
            eprintln!("no wgpu adapter; skipped");
            return;
        };
        let mut doc = Document::new("shadows", Size::new(210.0, 297.0));
        let layer = doc.pages[0].layers[0].id;
        let colours = [(220, 60, 60), (60, 140, 220), (240, 180, 40), (80, 180, 90)];
        for (i, (r, g, b)) in colours.into_iter().enumerate() {
            let id = doc.ids_mut().shape();
            let (x, y) = (20.0 + (i % 2) as f64 * 95.0, 30.0 + (i / 2) as f64 * 130.0);
            let kind = if i % 2 == 0 {
                ShapeKind::Rect {
                    rect: Rect::new(x, y, x + 75.0, y + 100.0),
                    radius: 8.0,
                    corners: None,
                }
            } else {
                ShapeKind::Ellipse {
                    rect: Rect::new(x, y, x + 75.0, y + 100.0),
                    arc: None,
                }
            };
            let mut s = Shape::new(id, kind);
            s.fill = Fill::Solid(Color::rgb8(r, g, b));
            s.stroke = None;
            s.shadow = Some(tracedraw_core::Shadow {
                offset: Vec2::new(4.0, -4.0),
                opacity: 0.75,
                blur: 3.0 + 2.0 * i as f64,
                color: Color::BLACK,
                ..Default::default()
            });
            doc.layer_mut(layer).expect("layer").shapes.push(s);
        }
        let page = doc.pages[0].id;
        let zoom = 150.0 / 25.4;
        let opts = tracedraw_render::RenderOptions {
            width: (210.0 * zoom) as u32,
            height: (297.0 * zoom) as u32,
            view: tracedraw_render::ViewTransform {
                zoom,
                origin_x: 0.0,
                origin_y: 297.0 * zoom,
                stretch_y: 1.0,
            },
            draft: true,
            ..Default::default()
        };
        let time = |label: &str| {
            let t = std::time::Instant::now();
            let pm = tracedraw_render::render_page(&doc, page, &opts).expect("render");
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            eprintln!("{label}: {ms:.1} ms");
            pm
        };
        tracedraw_render::accel::set_blur_accelerator(None);
        let _ = time("processor (warm-up)");
        let cpu = time("processor");
        let blur = Arc::new(GpuBlur::new(device, queue).expect("shader"));
        blur.enabled.store(true, Ordering::Relaxed);
        tracedraw_render::accel::set_blur_accelerator(Some(blur));
        let _ = time("graphics card (warm-up)");
        let gpu = time("graphics card");
        tracedraw_render::accel::set_blur_accelerator(None);
        if let Ok(dir) = std::env::var("TRACEDRAW_COMPARE") {
            let _ = cpu.save_png(format!("{dir}/cpu.png"));
            let _ = gpu.save_png(format!("{dir}/gpu.png"));
        }
        let differ = cpu
            .data()
            .iter()
            .zip(gpu.data())
            .filter(|(a, b)| a != b)
            .count();
        eprintln!("bytes that differ: {differ}");
        assert_eq!(differ, 0);
    }
}
