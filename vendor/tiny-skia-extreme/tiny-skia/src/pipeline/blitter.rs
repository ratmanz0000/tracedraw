// Copyright 2016 Google Inc.
// Copyright 2020 Yevhenii Reizner
//
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{BlendMode, Color, LengthU32, Paint, PixmapRef, PremultipliedColorU8, Shader};
use crate::{ALPHA_U8_OPAQUE, ALPHA_U8_TRANSPARENT};

use crate::alpha_runs::AlphaRun;
use crate::blitter::{Blitter, Mask};
use crate::color::AlphaU8;
use crate::geom::ScreenIntRect;
use crate::mask::SubMaskRef;
use crate::math::LENGTH_U32_ONE;
use crate::pipeline::{self, RasterPipeline, RasterPipelineBuilder};
use crate::pixmap::SubPixmapMut;

pub struct RasterPipelineBlitter<'a, 'b: 'a> {
    mask: Option<SubMaskRef<'a>>,
    pixmap_src: PixmapRef<'a>,
    pixmap: &'a mut SubPixmapMut<'b>,
    memset2d_color: Option<PremultipliedColorU8>,
    blit_anti_h_rp: RasterPipeline,
    blit_rect_rp: RasterPipeline,
    blit_mask_rp: RasterPipeline,
    is_mask: bool,
    direct_aa: bool,
    gradient_aa: bool,
}

impl<'a, 'b: 'a> RasterPipelineBlitter<'a, 'b> {
    fn draw_runs<const GRADIENT: bool>(
        &mut self,
        mut x: u32,
        y: u32,
        aa: &mut [AlphaU8],
        runs: &mut [AlphaRun],
    ) {
        let mask_ctx = self.mask.map(|c| c.mask_ctx()).unwrap_or_default();

        let mut aa_offset = 0;
        let mut run_offset = 0;
        let mut run_opt = runs[0];
        while let Some(run) = run_opt {
            let width = LengthU32::from(run);

            // Adjacent coverage runs can share one lowp gradient evaluation.
            // Source interpolation at coverage 255 is exactly the source.
            if GRADIENT && aa[aa_offset] != 0 && width.get() < 16 {
                let mut end = aa_offset + width.get() as usize;
                let mut pixels = [0u8; 16];
                while let Some(n) = runs[end] {
                    let limit = end + n.get() as usize;
                    if limit - aa_offset > 16 {
                        break;
                    }
                    pixels[end - aa_offset..limit - aa_offset].fill(aa[end]);
                    end = limit;
                }
                if end > aa_offset + width.get() as usize {
                    pixels[..width.get() as usize].fill(aa[aa_offset]);
                    if let Some(span) = LengthU32::new((end - aa_offset) as u32) {
                        self.gradient_span(x, y, span, pixels);
                        x += span.get();
                        aa_offset = end;
                        run_offset = end;
                        run_opt = runs[end];
                        continue;
                    }
                }
            }

            match aa[aa_offset] {
                ALPHA_U8_TRANSPARENT => {}
                ALPHA_U8_OPAQUE => {
                    self.blit_h(x, y, width);
                }
                alpha if !GRADIENT && self.direct_aa && width.get() <= 8 => {
                    // Short spans otherwise pay for a full pipeline tail.
                    // Match lowp::lerp including its division bias.
                    let start = self.pixmap.offset(x as usize, y as usize);
                    let end = start + width.get() as usize;
                    let t = u16::from(alpha);
                    let mix = |d: u8, s: u16| ((u16::from(d) * (255 - t) + s * t + 255) >> 8) as u8;
                    if self.is_mask {
                        for a in &mut self.pixmap.data[start..end] {
                            *a = mix(*a, 255);
                        }
                    } else {
                        let src = self.blit_anti_h_rp.ctx.uniform_color.rgba;
                        for pixel in self.pixmap.data[start * 4..end * 4].chunks_exact_mut(4) {
                            for (d, &s) in pixel.iter_mut().zip(src.iter()) {
                                *d = mix(*d, s);
                            }
                        }
                    }
                }
                alpha => {
                    self.blit_anti_h_rp.ctx.current_coverage = alpha as f32 * (1.0 / 255.0);

                    let rect = ScreenIntRect::from_xywh_safe(x, y, width, LENGTH_U32_ONE);
                    self.blit_anti_h_rp.run(
                        &rect,
                        pipeline::AAMaskCtx::default(),
                        mask_ctx,
                        self.pixmap_src,
                        self.pixmap,
                    );
                }
            }

            x += width.get();
            run_offset += usize::from(run.get());
            aa_offset += usize::from(run.get());
            run_opt = runs[run_offset];
        }
    }

    fn gradient_span(&mut self, x: u32, y: u32, width: LengthU32, pixels: [u8; 16]) {
        let rect = ScreenIntRect::from_xywh_safe(x, y, width, LENGTH_U32_ONE);
        let coverage = pipeline::AAMaskCtx {
            pixels,
            stride: 0,
            shift: x as usize,
        };
        self.blit_mask_rp.run(
            &rect,
            coverage,
            pipeline::MaskCtx::default(),
            self.pixmap_src,
            self.pixmap,
        );
    }

    pub fn new(
        paint: &Paint<'a>,
        mask: Option<SubMaskRef<'a>>,
        pixmap: &'a mut SubPixmapMut<'b>,
    ) -> Option<Self> {
        // Make sure that `mask` has the same size as `pixmap`.
        if let Some(mask) = mask {
            if mask.size.width() != pixmap.size.width()
                || mask.size.height() != pixmap.size.height()
            {
                log::warn!("Pixmap and Mask are expected to have the same size");
                return None;
            }
        }

        // Fast-reject.
        // This is basically SkInterpretXfermode().
        match paint.blend_mode {
            // `Destination` keep the pixmap unchanged. Nothing to do here.
            BlendMode::Destination => return None,
            BlendMode::DestinationIn if paint.shader.is_opaque() && paint.is_solid_color() => {
                return None
            }
            _ => {}
        }

        // We can strength-reduce SourceOver into Source when opaque.
        let mut blend_mode = paint.blend_mode;
        if paint.shader.is_opaque() && blend_mode == BlendMode::SourceOver && mask.is_none() {
            blend_mode = BlendMode::Source;
        }

        // When we're drawing a constant color in Source mode, we can sometimes just memset.
        let mut memset2d_color = None;
        if paint.is_solid_color() && blend_mode == BlendMode::Source && mask.is_none() {
            // Unlike Skia, our shader cannot be constant.
            // Therefore there is no need to run a raster pipeline to get shader's color.
            if let Shader::SolidColor(ref color) = paint.shader {
                memset2d_color = Some(color.premultiply().to_color_u8());
            }
        };

        // Clear is just a transparent color memset.
        if blend_mode == BlendMode::Clear && !paint.anti_alias && mask.is_none() {
            blend_mode = BlendMode::Source;
            memset2d_color = Some(PremultipliedColorU8::TRANSPARENT);
        }

        let blit_anti_h_rp = {
            let mut p = RasterPipelineBuilder::new();
            p.set_force_hq_pipeline(paint.force_hq_pipeline);
            if !paint.shader.push_stages(paint.colorspace, &mut p) {
                return None;
            }

            if mask.is_some() {
                p.push(pipeline::Stage::MaskU8);
            }

            if blend_mode.should_pre_scale_coverage() {
                p.push(pipeline::Stage::Scale1Float);
                p.push(pipeline::Stage::LoadDestination);
                if let Some(stage) = paint.colorspace.expand_dest_stage() {
                    p.push(stage);
                }
                if let Some(blend_stage) = blend_mode.to_stage() {
                    p.push(blend_stage);
                }
            } else {
                p.push(pipeline::Stage::LoadDestination);
                if let Some(stage) = paint.colorspace.expand_dest_stage() {
                    p.push(stage);
                }
                if let Some(blend_stage) = blend_mode.to_stage() {
                    p.push(blend_stage);
                }

                p.push(pipeline::Stage::Lerp1Float);
            }

            if let Some(stage) = paint.colorspace.compress_stage() {
                p.push(stage);
            }
            p.push(pipeline::Stage::Store);

            p.compile()
        };

        let blit_rect_rp = {
            let mut p = RasterPipelineBuilder::new();
            p.set_force_hq_pipeline(paint.force_hq_pipeline);
            if !paint.shader.push_stages(paint.colorspace, &mut p) {
                return None;
            }

            if mask.is_some() {
                p.push(pipeline::Stage::MaskU8);
            }

            if blend_mode == BlendMode::SourceOver && mask.is_none() {
                if let Some(stage) = paint.colorspace.compress_stage() {
                    p.push(stage);
                }
                // TODO: ignore when dither_rate is non-zero
                p.push(pipeline::Stage::SourceOverRgba);
            } else {
                if blend_mode != BlendMode::Source {
                    p.push(pipeline::Stage::LoadDestination);
                    if let Some(blend_stage) = blend_mode.to_stage() {
                        if let Some(stage) = paint.colorspace.expand_dest_stage() {
                            p.push(stage);
                        }
                        p.push(blend_stage);
                    }
                }

                if let Some(stage) = paint.colorspace.compress_stage() {
                    p.push(stage);
                }
                p.push(pipeline::Stage::Store);
            }

            p.compile()
        };

        let blit_mask_rp = {
            let mut p = RasterPipelineBuilder::new();
            p.set_force_hq_pipeline(paint.force_hq_pipeline);
            if !paint.shader.push_stages(paint.colorspace, &mut p) {
                return None;
            }

            if mask.is_some() {
                p.push(pipeline::Stage::MaskU8);
            }

            if blend_mode.should_pre_scale_coverage() {
                p.push(pipeline::Stage::ScaleU8);
                p.push(pipeline::Stage::LoadDestination);
                if let Some(stage) = paint.colorspace.expand_dest_stage() {
                    p.push(stage);
                }
                if let Some(blend_stage) = blend_mode.to_stage() {
                    p.push(blend_stage);
                }
            } else {
                p.push(pipeline::Stage::LoadDestination);
                if let Some(stage) = paint.colorspace.expand_dest_stage() {
                    p.push(stage);
                }
                if let Some(blend_stage) = blend_mode.to_stage() {
                    p.push(blend_stage);
                }

                p.push(pipeline::Stage::LerpU8);
            }

            if let Some(stage) = paint.colorspace.compress_stage() {
                p.push(stage);
            }
            p.push(pipeline::Stage::Store);

            p.compile()
        };

        let pixmap_src = match paint.shader {
            Shader::Pattern(ref patt) => patt.pixmap,
            // Just a dummy one.
            _ => PixmapRef::from_bytes(&[0, 0, 0, 0], 1, 1).unwrap(),
        };

        let gradient_aa = mask.is_none()
            && matches!(blend_mode, BlendMode::Source | BlendMode::SourceOver)
            && matches!(
                paint.shader,
                Shader::LinearGradient(_) | Shader::RadialGradient(_)
            )
            && matches!(blit_mask_rp.kind, pipeline::RasterPipelineKind::Low { .. })
            && paint.colorspace == crate::ColorSpace::Linear;
        Some(RasterPipelineBlitter {
            gradient_aa,
            mask,
            pixmap_src,
            pixmap,
            memset2d_color,
            blit_anti_h_rp,
            blit_rect_rp,
            blit_mask_rp,
            is_mask: false,
            direct_aa: memset2d_color.is_some()
                && blend_mode == BlendMode::Source
                && paint.colorspace == crate::ColorSpace::Linear
                && !paint.force_hq_pipeline,
        })
    }

    pub fn new_mask(pixmap: &'a mut SubPixmapMut<'b>) -> Option<Self> {
        let color = Color::WHITE.premultiply();

        let memset2d_color = Some(color.to_color_u8());

        let blit_anti_h_rp = {
            let mut p = RasterPipelineBuilder::new();
            p.push_uniform_color(color);
            p.push(pipeline::Stage::LoadDestinationU8);
            p.push(pipeline::Stage::Lerp1Float);
            p.push(pipeline::Stage::StoreU8);
            p.compile()
        };

        let blit_rect_rp = {
            let mut p = RasterPipelineBuilder::new();
            p.push_uniform_color(color);
            p.push(pipeline::Stage::StoreU8);
            p.compile()
        };

        let blit_mask_rp = {
            let mut p = RasterPipelineBuilder::new();
            p.push_uniform_color(color);
            p.push(pipeline::Stage::LoadDestinationU8);
            p.push(pipeline::Stage::LerpU8);
            p.push(pipeline::Stage::StoreU8);
            p.compile()
        };

        Some(RasterPipelineBlitter {
            mask: None,
            pixmap_src: PixmapRef::from_bytes(&[0, 0, 0, 0], 1, 1).unwrap(),
            pixmap,
            memset2d_color,
            blit_anti_h_rp,
            blit_rect_rp,
            blit_mask_rp,
            is_mask: true,
            direct_aa: true,
            gradient_aa: false,
        })
    }
}

impl Blitter for RasterPipelineBlitter<'_, '_> {
    fn blit_h(&mut self, x: u32, y: u32, width: LengthU32) {
        if let Some(c) = self.memset2d_color {
            let start = self.pixmap.offset(x as usize, y as usize);
            let end = start + width.get() as usize;
            if self.is_mask {
                self.pixmap.data[start..end].fill(c.alpha());
            } else {
                self.pixmap.pixels_mut()[start..end].fill(c);
            }
            return;
        }
        let r = ScreenIntRect::from_xywh_safe(x, y, width, LENGTH_U32_ONE);
        self.blit_rect(&r);
    }

    fn blit_anti_h(&mut self, x: u32, y: u32, aa: &mut [AlphaU8], runs: &mut [AlphaRun]) {
        if self.gradient_aa {
            self.draw_runs::<true>(x, y, aa, runs)
        } else {
            self.draw_runs::<false>(x, y, aa, runs)
        }
    }

    fn blit_v(&mut self, x: u32, y: u32, height: LengthU32, alpha: AlphaU8) {
        let bounds = ScreenIntRect::from_xywh_safe(x, y, LENGTH_U32_ONE, height);

        let mask = Mask {
            image: [alpha, alpha],
            bounds,
            row_bytes: 0, // so we reuse the 1 "row" for all of height
        };

        self.blit_mask(&mask, &bounds);
    }

    fn blit_anti_h2(&mut self, x: u32, y: u32, alpha0: AlphaU8, alpha1: AlphaU8) {
        let bounds = ScreenIntRect::from_xywh(x, y, 2, 1).unwrap();

        let mask = Mask {
            image: [alpha0, alpha1],
            bounds,
            row_bytes: 2,
        };

        self.blit_mask(&mask, &bounds);
    }

    fn blit_anti_v2(&mut self, x: u32, y: u32, alpha0: AlphaU8, alpha1: AlphaU8) {
        let bounds = ScreenIntRect::from_xywh(x, y, 1, 2).unwrap();

        let mask = Mask {
            image: [alpha0, alpha1],
            bounds,
            row_bytes: 1,
        };

        self.blit_mask(&mask, &bounds);
    }

    fn blit_rect(&mut self, rect: &ScreenIntRect) {
        if let Some(c) = self.memset2d_color {
            if self.is_mask {
                for y in 0..rect.height() {
                    let start = self
                        .pixmap
                        .offset(rect.x() as usize, (rect.y() + y) as usize);
                    let end = start + rect.width() as usize;
                    self.pixmap.data[start..end]
                        .iter_mut()
                        .for_each(|p| *p = c.alpha());
                }
            } else {
                for y in 0..rect.height() {
                    let start = self
                        .pixmap
                        .offset(rect.x() as usize, (rect.y() + y) as usize);
                    let end = start + rect.width() as usize;
                    self.pixmap.pixels_mut()[start..end]
                        .iter_mut()
                        .for_each(|p| *p = c);
                }
            }

            return;
        }

        let mask_ctx = self.mask.map(|c| c.mask_ctx()).unwrap_or_default();

        self.blit_rect_rp.run(
            rect,
            pipeline::AAMaskCtx::default(),
            mask_ctx,
            self.pixmap_src,
            self.pixmap,
        );
    }

    fn blit_mask(&mut self, mask: &Mask, clip: &ScreenIntRect) {
        let aa_mask_ctx = pipeline::AAMaskCtx {
            pixels: {
                let mut pixels = [0; 16];
                pixels[..2].copy_from_slice(&mask.image);
                pixels
            },
            stride: mask.row_bytes,
            shift: (mask.bounds.left() + mask.bounds.top() * mask.row_bytes) as usize,
        };

        let mask_ctx = self.mask.map(|c| c.mask_ctx()).unwrap_or_default();

        self.blit_mask_rp
            .run(clip, aa_mask_ctx, mask_ctx, self.pixmap_src, self.pixmap);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::num::NonZeroU16;

    #[test]
    fn gradient_batches_match_separate_runs() {
        use crate::{GradientStop, LinearGradient, Point, RadialGradient, SpreadMode, Transform};
        for radial in [false, true] {
            for alpha in [137, 255] {
                let a = Point::from_xy(2.25, 6.5);
                let b = Point::from_xy(53.75, 44.5);
                let stops = alloc::vec![
                    GradientStop::new(0., Color::from_rgba8(10, 75, 208, alpha)),
                    GradientStop::new(0.45, Color::from_rgba8(218, 14, 91, alpha)),
                    GradientStop::new(1., Color::from_rgba8(22, 199, 78, 255))
                ];
                let shader = if radial {
                    RadialGradient::new(
                        a,
                        0.,
                        a,
                        54.,
                        stops,
                        SpreadMode::Pad,
                        Transform::identity(),
                    )
                    .unwrap()
                } else {
                    LinearGradient::new(a, b, stops, SpreadMode::Pad, Transform::identity())
                        .unwrap()
                };
                let paint = Paint {
                    shader,
                    ..Paint::default()
                };
                let render = |batch| {
                    let mut image = crate::Pixmap::new(64, 64).unwrap();
                    image.fill(Color::from_rgba8(155, 76, 239, 189));
                    {
                        let mut pm = image.as_mut();
                        let mut sub = pm.as_subpixmap();
                        let mut dst = RasterPipelineBlitter::new(&paint, None, &mut sub).unwrap();
                        assert!(dst.gradient_aa);
                        dst.gradient_aa = batch;
                        for y in 0..32 {
                            let mut aa = [0; 61];
                            let mut runs = [None; 61];
                            for i in 0..60 {
                                aa[i] = match i % 7 {
                                    0 => 0,
                                    1 => 255,
                                    _ => (i * 17 + y * 43) as u8,
                                };
                                runs[i] = NonZeroU16::new(1);
                            }
                            dst.blit_anti_h(3, y as u32, &mut aa, &mut runs);
                        }
                    }
                    image
                };
                assert!(
                    render(true).data() == render(false).data(),
                    "radial {radial} alpha {alpha}"
                );
            }
        }
    }

    #[test]
    fn short_runs_match_pipeline() {
        for mask in [false, true] {
            for source_alpha in [1, 127, 255] {
                let render = |direct| {
                    let mut pixels = crate::Pixmap::new(16, 256).unwrap();
                    pixels.fill(Color::from_rgba8(205, 143, 15, 213));
                    let mut paint = Paint::default();
                    paint.set_color_rgba8(37, 104, 235, source_alpha);
                    paint.blend_mode = BlendMode::Source;
                    {
                        let mut pm = pixels.as_mut();
                        let mut sub = pm.as_subpixmap();
                        let mut dst = if mask {
                            RasterPipelineBlitter::new_mask(&mut sub)
                        } else {
                            RasterPipelineBlitter::new(&paint, None, &mut sub)
                        }
                        .unwrap();
                        assert!(dst.direct_aa);
                        dst.direct_aa = direct;
                        for y in 0..256 {
                            let mut runs = [None; 10];
                            runs[0] = NonZeroU16::new(1 + y as u16 % 9);
                            dst.blit_anti_h(3, y, &mut [y as u8; 10], &mut runs);
                        }
                    }
                    pixels
                };
                assert!(render(true).data() == render(false).data());
            }
        }
    }
}
