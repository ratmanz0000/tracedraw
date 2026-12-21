//! Exact full-frame misses. Only callers with band-local paint may opt in.
#[cfg(feature = "wgpu30")]
use crate::wgpu::{TextureDescriptor, TextureDimension, TextureUsages};
use crate::{
    Camera, Error, MapRenderer, Scene,
    wgpu::{CommandEncoder, Device, Queue, Texture},
};
use std::time::Instant;

pub(super) fn clock() -> Option<Instant> {
    #[cfg(target_arch = "wasm32")]
    return None;
    #[cfg(not(target_arch = "wasm32"))]
    {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        ENABLED
            .get_or_init(|| std::env::var_os("TRACEDRAW_EDGE_TRACE").is_some())
            .then(Instant::now)
    }
}

pub(super) fn us(start: Option<Instant>) -> u128 {
    start.map_or(0, |t| t.elapsed().as_micros())
}

#[derive(Default)]
struct Stages {
    bands: usize,
    setup: u128,
    draw: u128,
    encode: u128,
    finish: u128,
    submit: u128,
}

#[cfg(feature = "wgpu30")]
#[derive(Clone, Copy)]
struct Band {
    origin: u16,
    skip: u16,
    rows: u16,
}

#[cfg(feature = "wgpu30")]
fn split(w: u16, h: u16, c: Camera, spare: u64) -> Option<(u16, [Band; 2])> {
    // Both cameras keep the same sample phase. The guard on each side of
    // the cut is four 4-pixel Vello tile rows. Never resample either band.
    const PAD: u16 = 16;
    if h < 384 || w < 512 || c.y.fract() != 0. {
        return None;
    }
    let cut = h.div_ceil(32) * 16;
    let height = cut + PAD;
    if u64::from(w) * u64::from(height) * 4 > spare {
        return None;
    }
    Some((
        height,
        [
            Band {
                origin: 0,
                skip: 0,
                rows: cut,
            },
            Band {
                origin: cut - PAD,
                skip: PAD,
                rows: h - cut,
            },
        ],
    ))
}

impl MapRenderer {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn submit_full(
        &mut self,
        d: &Device,
        q: &Queue,
        t: &Texture,
        c: Camera,
        mut enc: CommandEncoder,
        allow_bands: bool,
        draw: impl crate::Draw,
    ) -> Result<(), Error> {
        let start = clock();
        let mut times = Stages::default();
        #[cfg(not(feature = "wgpu30"))]
        let _ = allow_bands;

        #[cfg(feature = "wgpu30")]
        if allow_bands
            && let Some(pool) = self.tiles.pool.as_ref()
            && let Some((height, bands)) = split(
                self.w,
                self.h,
                c,
                self.spare.saturating_sub(
                    self.neighborhood.as_ref().map_or(0, |(_, _, _, tex)| {
                        u64::from(tex.width()) * u64::from(tex.height()) * 4
                    }),
                ),
            )
        {
            // Never retain the cold frame's full command list alongside both bands.
            self.scene = None;
            let w = self.w;
            // This renderer has immutable dimensions and format. Each copy
            // precedes the next write on the same device queue.
            let scratch = self.band_scratch.get_or_insert_with(|| {
                d.create_texture(&TextureDescriptor {
                    label: Some("Full view band"),
                    size: crate::wgpu::Extent3d {
                        height: height.into(),
                        ..t.size()
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: TextureDimension::D2,
                    format: t.format(),
                    usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::COPY_SRC,
                    view_formats: &[],
                })
            });
            times.setup = us(start);
            // Each band uses one persistent backend. No additional
            // atlas allocation is needed beyond the tile and full caches.
            let front = std::sync::Mutex::new(&mut self.full);
            let back = std::sync::Mutex::new(&mut self.tiles.renderer);
            let lane = |band: Band| {
                if draw.atlas() && band.origin != 0 {
                    &back
                } else {
                    &front
                }
            };
            crate::tiles::pipeline(
                Some(pool),
                &bands,
                |band| {
                    let before = us(start);
                    let mut scene = Scene::new(w, height);
                    let camera = Camera {
                        y: c.y - f64::from(band.origin),
                        ..c
                    };
                    if draw.atlas() {
                        let mut r = lane(*band).lock().map_err(|_| Error::Render)?;
                        draw.record(&mut scene, w, height, camera, Some((&mut **r, d, q)))?;
                    } else {
                        draw.record(&mut scene, w, height, camera, None)?;
                    }
                    Ok::<_, Error>((scene, us(start) - before))
                },
                |band, result| {
                    let (scene, elapsed) = result?;
                    times.bands += 1;
                    times.draw = times.draw.max(elapsed);
                    let before = us(start);
                    // Submit the first completed band before reusing scratch.
                    // Append the anchor copy to the last band's encoder, in
                    // completion order, regardless of its vertical position.
                    let mut early = (times.bands < bands.len())
                        .then(|| d.create_command_encoder(&Default::default()));
                    let cmd = early.as_mut().unwrap_or(&mut enc);
                    lane(band)
                        .lock()
                        .map_err(|_| Error::Render)?
                        .render(&scene, d, q, cmd, scratch)?;
                    let mut src = scratch.as_image_copy();
                    src.origin.y = band.skip.into();
                    let mut dst = t.as_image_copy();
                    dst.origin.y = (band.origin + band.skip).into();
                    cmd.copy_texture_to_texture(
                        src,
                        dst,
                        crate::wgpu::Extent3d {
                            height: band.rows.into(),
                            ..t.size()
                        },
                    );
                    let encoded = us(start);
                    times.encode += encoded - before;
                    if let Some(cmd) = early {
                        let commands = cmd.finish();
                        let finished = us(start);
                        times.finish += finished - encoded;
                        q.submit([commands]);
                        times.submit += us(start) - finished;
                    }
                    Ok(())
                },
            )?;
            if times.bands != 2 {
                return Err(Error::Render);
            }
        }
        if times.bands == 0 {
            let scene = self.scene.get_or_insert_with(|| Scene::new(self.w, self.h));
            scene.reset();
            times.setup = us(start);
            draw.record(scene, self.w, self.h, c, Some((&mut self.full, d, q)))?;
            let drawn = us(start);
            times.draw = drawn - times.setup;
            self.full.render(scene, d, q, &mut enc, t)?;
            times.encode = us(start) - drawn;
        }

        // The anchor is published only after both disjoint copies were recorded.
        let rendered = us(start);
        self.anchors.store(d, &mut enc, t, c);
        let anchored = us(start);
        let commands = enc.finish();
        let finished = us(start);
        q.submit([commands]);
        if start.is_some() {
            use std::io::Write;
            let total = us(start);
            let _ = writeln!(
                std::io::stderr(),
                "extreme full camera={c:?} bands={} setup_us={} draw_max_us={} encode_us={} anchor_us={} finish_us={} submit_us={} wall_us={}",
                times.bands.max(1),
                times.setup,
                times.draw,
                times.encode,
                anchored - rendered,
                times.finish + (finished - anchored),
                times.submit + (total - finished),
                total
            );
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "wgpu30"))]
mod tests {
    use super::*;
    #[test]
    fn bands_cover_every_row_once_with_matching_phase_and_budget() {
        let c = Camera {
            zoom: 0.4947395622730255,
            x: 234.,
            y: 610.,
        };
        for h in [384, 385, 617, 720, 1080, u16::MAX] {
            let (height, [a, b]) = split(1109, h, c, u64::MAX).unwrap();
            assert_eq!(a.origin + a.skip, 0);
            assert_eq!(a.rows, b.origin + b.skip);
            assert_eq!(a.rows + b.rows, h);
            assert_eq!(b.origin % 4, 0);
            assert!(a.rows + 16 <= height);
            assert!(b.skip >= 16 && b.skip + b.rows <= height);
            assert!(split(1109, h, c, 4 * 1109 * u64::from(height) - 1).is_none());
        }
        assert!(split(1109, 617, Camera { y: 0.125, ..c }, u64::MAX).is_none());
        assert!(split(1109, 128, c, u64::MAX).is_none());
    }
}
