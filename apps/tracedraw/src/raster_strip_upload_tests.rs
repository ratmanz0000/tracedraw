use super::{BandedPicture, ColorImage, Context, Job, JobPicture, Key, Raster, TextureId, TextureOptions};
use egui::{Color32, ImageData, RawInput};
use std::sync::{mpsc::{channel, sync_channel, Sender}, Arc};
use tracedraw_core::Document;

type Finish = Option<(JobPicture, f64, bool)>;

struct Preview {
    ctx: Context,
    raster: Raster,
    finish: Sender<Finish>,
    image: ColorImage,
    incoming: TextureId,
    staged: Option<ColorImage>,
    rows: Vec<(u32, Arc<ColorImage>)>,
}

fn sample_image() -> ColorImage {
    let mut image = ColorImage::filled([8, 16], Color32::TRANSPARENT);
    for (y, row) in image.pixels_mut().chunks_exact_mut(8).enumerate() {
        for (x, pixel) in row.iter_mut().enumerate() {
            let alpha = ((x * 13 + y * 17) % 256) as u8;
            *pixel = Color32::from_rgba_premultiplied(alpha / 2, alpha / 3, alpha / 4, alpha);
        }
    }
    image
}

fn preview(rects: &[[u32; 4]], approximate: bool) -> Preview {
    let ctx = Context::default();
    let mut raster = Raster::default();
    let image = sample_image();
    let [width, height] = image.resolution();
    let (finish, rx) = channel();
    let (send, bands) = sync_channel(rects.len() + usize::from(approximate));
    if approximate {
        send.send((
            [0, 0],
            ColorImage::filled([width, 1], Color32::LIGHT_BLUE).into(),
            true,
        ))
        .expect("queue temporary pixels");
    }
    let mut cuts = vec![0, height];
    for &[x0, y0, x1, y1] in rects {
        let (x0, y0, x1, y1) = (x0 as usize, y0 as usize, x1 as usize, y1 as usize);
        let pixels = (y0..y1)
            .flat_map(|y| &image.pixels()[y * width + x0..y * width + x1])
            .copied()
            .collect();
        let rows = ColorImage::new([x1 - x0, y1 - y0], pixels);
        cuts.extend([y0, y1]);
        send.send(([x0 as u32, y0 as u32], rows.into(), false))
            .expect("queue exact rows");
    }
    let doc = Document::default();
    let size = (width as u32, height as u32);
    raster.job = Some(Job {
        pan_parts: None,
        key: Key {
            revision: 1,
            page: doc.pages[0].id,
            zoom: 1.0,
            ppp: 1.0,
            offset: egui::Vec2::ZERO,
            size,
            draft: false,
            quality: Default::default(),
            preview: None,
            wireframe: false,
            simulate_overprints: false,
            complex_effects: true,
            proof: false,
            focus: None,
            pixels: None,
        },
        page_rect: None,
        rx,
        cancel: Default::default(),
        bands: Some(super::PreviewInbox { regular: bands, cursor: None, expanded_landing: false }),
        incoming: None,
        arrived: Vec::new(),
        approximate: None,
        pan_viewport_ready: None,
        size,
        filter: TextureOptions::LINEAR,
        fine: false,
    });
    let mut output = ctx.run_ui(RawInput::default(), |ui| {
        assert!(raster.poll_job(ui.ctx()), "final render is still in flight");
    });
    let incoming = raster
        .job
        .as_ref()
        .and_then(|job| job.incoming.as_ref())
        .expect("partial texture")
        .id();
    let mut staged = None;
    let updates = take_updates(&mut output.textures_delta, incoming);
    replay_updates(&mut staged, &updates);
    cuts.sort_unstable();
    cuts.dedup();
    let rows = cuts.windows(2).map(|cut| {
        let (top, bottom) = (cut[0], cut[1]);
        let pixels = image.pixels()[top * width..bottom * width].to_vec();
        (top as u32, Arc::new(ColorImage::new([width, bottom - top], pixels)))
    }).collect();
    Preview {
        ctx,
        raster,
        finish,
        image,
        incoming,
        staged,
        rows,
    }
}

fn take_updates(
    delta: &mut egui::TexturesDelta,
    texture: TextureId,
) -> Vec<egui::epaint::ImageDelta> {
    let updates = delta
        .set
        .remove(&texture)
        .map(|set| set.into_vec())
        .unwrap_or_default();
    delta.clear();
    updates
}

fn replay_updates(current: &mut Option<ColorImage>, updates: &[egui::epaint::ImageDelta]) {
    for update in updates {
        let ImageData::Color(image) = &update.image;
        if let Some([x, y]) = update.pos {
            let current = current.as_mut().expect("whole image allocated first");
            let [patch_width, patch_height] = image.resolution();
            let [width, height] = current.resolution();
            assert!(x + patch_width <= width && y + patch_height <= height);
            for (row, pixels) in image.pixels().chunks_exact(patch_width).enumerate() {
                let start = (y + row) * width + x;
                current.pixels_mut()[start..start + patch_width].copy_from_slice(pixels);
            }
        } else {
            *current = Some((**image).clone());
        }
    }
}

impl Preview {
    fn complete(&mut self, banded: bool, stable_pan: bool) -> Vec<egui::epaint::ImageDelta> {
        let picture = if banded {
            JobPicture::Banded(BandedPicture::new(self.image.resolution(), self.rows.clone()).unwrap())
        } else {
            JobPicture::Whole(self.image.clone())
        };
        self.finish
            .send(Some((picture, 0.1, stable_pan)))
            .expect("commit final picture");
        let mut output = self.ctx.run_ui(RawInput::default(), |ui| {
            assert!(!self.raster.poll_job(ui.ctx()));
        });
        take_updates(&mut output.textures_delta, self.final_texture())
    }

    fn final_texture(&self) -> TextureId {
        self.raster
            .texture
            .as_ref()
            .expect("final picture installed")
            .id()
    }
}

#[test]
fn banded_picture_uploads_only_missing_rows_to_the_preview_texture() {
    // Deliver bands out of order, leaving a gap in the middle and at
    // the bottom. Transparent and translucent pixels must survive too.
    let mut preview = preview(&[[0, 8, 8, 15], [0, 0, 8, 6]], false);
    let updates = preview.complete(true, false);
    assert_eq!(preview.final_texture(), preview.incoming);
    let patches: Vec<_> = updates
        .iter()
        .map(|patch| (patch.pos, patch.image.size()))
        .collect();
    assert_eq!(patches, [(Some([0, 6]), [8, 2]), (Some([0, 15]), [8, 1])]);
    let ImageData::Color(actual) = &updates[0].image;
    assert!(Arc::ptr_eq(actual, &preview.rows[1].1));
    replay_updates(&mut preview.staged, &updates);
    assert_eq!(preview.staged.as_ref(), Some(&preview.image));
}

#[test]
fn complete_exact_strips_require_no_final_upload() {
    let mut preview = preview(&[[0, 8, 8, 16], [0, 0, 8, 8]], false);
    let updates = preview.complete(true, false);
    assert_eq!(preview.final_texture(), preview.incoming);
    assert!(updates.is_empty());
    assert_eq!(preview.staged.as_ref(), Some(&preview.image));
}

#[test]
fn unsafe_gaps_fall_back_to_a_whole_upload() {
    let cases: &[(&[[u32; 4]], bool, bool, bool)] = &[
        // Partial-width or overlapping.
        (&[[0, 0, 7, 8], [0, 8, 8, 15]], false, true, false),
        (&[[0, 0, 8, 9], [0, 8, 8, 15]], false, true, false),
        // An unproven final picture, a pan result, or approximate pixels.
        (&[[0, 1, 8, 16]], false, false, false),
        (&[[0, 1, 8, 16]], false, true, true),
        (&[[0, 1, 8, 16]], true, true, false),
    ];
    for &(rects, approximate, banded, stable_pan) in cases {
        let mut preview = preview(rects, approximate);
        let updates = preview.complete(banded, stable_pan);
        let texture = preview.final_texture();
        assert_ne!(texture, preview.incoming);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].pos, None);
        let mut loaded = None;
        replay_updates(&mut loaded, &updates);
        assert_eq!(loaded.as_ref(), Some(&preview.image));
    }
}

#[test]
fn a_large_gap_uploads_only_the_missing_exact_band() {
    let mut preview = preview(&[[0, 0, 8, 4]], false);
    let updates = preview.complete(true, false);
    assert_eq!(preview.final_texture(), preview.incoming);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].pos, Some([0, 4]));
    assert_eq!(updates[0].image.size(), [8, 12]);
    replay_updates(&mut preview.staged, &updates);
    assert_eq!(preview.staged.as_ref(), Some(&preview.image));
}
