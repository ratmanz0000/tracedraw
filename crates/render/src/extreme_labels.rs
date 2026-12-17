//! Reuse validated short label outlines across moves on one page.
use super::{Arc, BezPath, Cmd, Fill, Shape};
use rayon::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{collections::HashMap, sync::OnceLock};
use tracedraw_core::document::text_outline::{shared_outline, TextRequest};

// Only a scheduling hint. Concurrent documents can share the processor,
// but never their outlines. Scope the limit to the actual preview lifetime,
// including early returns for cancellation and failed renders.
static PREVIEWS: AtomicUsize = AtomicUsize::new(0);

fn limit_workers(counter: &AtomicUsize) -> impl Drop + '_ {
    struct Guard<'a>(&'a AtomicUsize);
    impl Drop for Guard<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }
    counter.fetch_add(1, Ordering::Relaxed);
    Guard(counter)
}

pub(crate) fn preparing_underlay() -> impl Drop {
    limit_workers(&PREVIEWS)
}

/// A bitmap upload and the first large group of labels have independent
/// inputs. Only run both on machines with room for the publishing thread,
/// one layout worker and the UI. Stop probing as soon as the threshold
/// is known and never walk a long suffix consisting solely of paths.
pub(super) fn overlap<'a>(shapes: impl Iterator<Item = &'a Shape>) -> bool {
    const MIN_LABELS: usize = 1024;
    shapes
        .take(MIN_LABELS * 4)
        .filter(|s| candidate(s).is_some())
        .nth(MIN_LABELS - 1)
        .is_some()
        && std::thread::available_parallelism().is_ok_and(|n| n.get() >= 3)
        && std::env::var_os("TRACEDRAW_LABEL_OVERLAP").is_none_or(|v| v != "0")
}

/// Publish on the caller's thread. Its callback may own a non-Send GPU
/// context. The scoped worker only borrows the immutable source and the
/// output vectors. Do not fan layout out to the pool during PNG decode.
pub(super) fn with_publication(
    overlap: bool,
    publish: impl FnOnce(),
    build: impl FnOnce() -> Option<usize> + Send,
) -> Option<usize> {
    if !overlap {
        publish();
        return build();
    }
    let mut pending = Some(build);
    let result = std::thread::scope(|scope| {
        let limit = preparing_underlay();
        let worker = std::thread::Builder::new()
            .name("map-labels".into())
            .spawn_scoped(scope, || (pending.take()?)());
        publish();
        drop(limit);
        // A failed build must propagate to the normal scene fallback.
        // Only failure to start a thread leaves work for the caller.
        worker.ok().map(|handle| handle.join().ok().flatten())
    });
    result.unwrap_or_else(|| (pending.take()?)())
}

const BATCH: usize = 256;

// Amortize pool barriers over repeated placements. Keep the first batch
// small and recheck preview pressure often while new layouts dominate.
fn next_batch(placed: usize, fresh: usize, parallel: bool) -> usize {
    if parallel && fresh >= 8 && fresh <= placed / 2 {
        (placed * 2).min(BATCH * 4)
    } else {
        BATCH
    }
}
const MAX_LABELS: usize = 32_768;

#[derive(Hash, PartialEq, Eq)]
struct Key<'a> {
    text: &'a str,
    family: &'a str,
    size: u64,
    bold: bool,
    italic: bool,
}

fn candidate(s: &Shape) -> Option<(Key<'_>, TextRequest<'_>)> {
    let req = TextRequest::from_kind(&s.kind)?;
    let [run] = req.spans else { return None };
    if req.on_path.is_some()
        || !super::translation_only(s.transform)
        || s.stroke.is_some()
        || s.opacity == 0.
        || !matches!(s.fill, Fill::Solid(_))
        || run.text.len() > 64
        || run.font_family.len() > 128
        || run.text.contains('\t')
    {
        return None;
    }
    Some((
        Key {
            text: &run.text,
            family: &run.font_family,
            size: run.size_pt.to_bits(),
            bold: run.bold,
            italic: run.italic,
        },
        req,
    ))
}

/// One page, bounded by MAX_LABELS and the scene segment budget. The
/// ordinal is only a lookup hint. Recheck all layout inputs on every hit.
#[derive(Default)]
pub struct LabelCache {
    context: Option<(u64, u64, bool)>,
    slots: Vec<Option<Arc<Cached>>>,
}

struct Cached {
    span: tracedraw_core::TextSpan,
    para: tracedraw_core::document::ParagraphStyle,
    frame: Option<tracedraw_core::geometry::Size>,
    align: tracedraw_core::document::TextAlign,
    command: Cmd,
    run: Option<Arc<super::atlas::Run>>,
}

impl LabelCache {
    pub(super) fn begin(&mut self, generation: u64, atlas: bool) {
        let context = (generation, tracedraw_core::default_tab_step().to_bits(), atlas);
        if self.context.replace(context) != Some(context) {
            self.slots.clear();
        }
    }

    fn lookup(&self, id: usize, req: &TextRequest) -> Option<Arc<Cached>> {
        let item = self.slots.get(id)?.as_ref()?;
        (req.spans == std::slice::from_ref(&item.span)
            && req.para == &item.para && req.frame == item.frame
            && req.align == item.align && req.on_path.is_none()).then(|| item.clone())
    }
}

struct Label<'a> {
    cached: Option<Arc<Cached>>,
    request: TextRequest<'a>,
    command: Option<Cmd>,
    preview: Option<Box<tracedraw_core::document::text_outline::GlyphLayout>>,
}

impl Label<'_> {
    fn retain(&mut self, run: Option<Arc<super::atlas::Run>>) {
        let [span] = self.request.spans else { return };
        let Some(command) = self.command.take() else { return };
        self.cached = Some(Arc::new(Cached {
            span: span.clone(),
            para: self.request.para.clone(),
            frame: self.request.frame,
            align: self.request.align,
            command,
            run,
        }));
    }

    fn resolve(&mut self, atlas: bool) {
        if self.cached.is_some() {
            return;
        }
        if atlas {
            if let Some((path, glyphs)) =
                tracedraw_core::document::text_outline::shared_preview_layout(&self.request)
            {
                self.preview = Some(Box::new(glyphs));
                self.prepare(|_| Some(path));
                return;
            }
        }
        self.prepare(shared_outline);
    }

    fn prepare(&mut self, lookup: impl FnOnce(&TextRequest) -> Option<Arc<BezPath>>) {
        self.command = lookup(&self.request)
            .filter(|p| !p.elements().is_empty())
            .and_then(|path| Cmd::from_shared(path, 0.));
    }
}

#[derive(Default)]
struct Labels<'a> {
    slots: HashMap<Key<'a>, usize>,
    entries: Vec<Label<'a>>,
}

impl<'a> Labels<'a> {
    fn register(&mut self, s: &'a Shape) -> Option<usize> {
        use std::collections::hash_map::Entry;
        let (key, request) = candidate(s)?;
        match self.slots.entry(key) {
            Entry::Occupied(slot) => {
                let id = *slot.get();
                let first = &self.entries.get(id)?.request;
                // A short key only selects a candidate. Check every layout
                // input except placement before sharing the validated command.
                (first.frame == request.frame
                    && first.align == request.align
                    && first.para == request.para
                    && first.spans == request.spans)
                    .then_some(id)
            }
            Entry::Vacant(slot) if self.entries.len() < MAX_LABELS => {
                let id = self.entries.len();
                self.entries.push(Label {
                    cached: None,
                    request,
                    command: None,
                    preview: None,
                });
                slot.insert(id);
                Some(id)
            }
            _ => None,
        }
    }

    fn command(&self, id: Option<usize>) -> Option<&Cmd> {
        let entry = self.entries.get(id?)?;
        entry.cached.as_ref().map(|c| &c.command).or(entry.command.as_ref())
    }
}

/// Resolve only first occurrences. The slots in the batch keep document
/// order and each placement still charges its own full segment count.
pub(super) fn visit<'a>(
    mut shapes: impl Iterator<Item = &'a Shape>,
    cache: Option<&mut LabelCache>,
    mut atlas: Option<&mut super::atlas::Labels>,
    active: &dyn Fn() -> bool,
    mut emit: impl FnMut(&'a Shape, Option<&Cmd>) -> Option<()>,
) -> Option<usize> {
    if std::env::var_os("TRACEDRAW_SCENE_GEOMETRY").is_some_and(|v| v == "0") {
        for (i, shape) in shapes.enumerate() {
            if i % BATCH == 0 && !active() {
                return None;
            }
            emit(shape, None)?;
        }
        return Some(0);
    }
    let mut labels = Labels::default();
    let mut batch = Vec::with_capacity(BATCH);
    let pool = OnceLock::new();
    let trace = std::env::var_os("TRACEDRAW_EDGE_TRACE").is_some();
    let mut timing = [0u128; 3];
    let mut parallel_batches = 0usize;
    let mut chunk = BATCH;
    loop {
        active().then_some(())?;
        let started = trace.then(std::time::Instant::now);
        let before = labels.entries.len();
        batch.extend(shapes.by_ref().take(chunk).map(|s| (s, labels.register(s))));
        if batch.is_empty() {
            if trace {
                log::info!(target: "tracedraw::edge_trace",
                    "extreme labels register_us={} prepare_us={} emit_us={} parallel_batches={parallel_batches}",
                    timing[0], timing[1], timing[2]);
            }
            if let Some(cache) = cache {
                cache.slots = labels.entries.iter_mut().map(|entry| entry.cached.take()).collect();
            }
            return Some(labels.entries.len());
        }
        let preparing = trace.then(std::time::Instant::now);
        if let Some(at) = started {
            timing[0] += at.elapsed().as_micros();
        }
        let fresh = labels.entries.get_mut(before..)?;
        if let Some(cache) = cache.as_deref() {
            for (offset, entry) in fresh.iter_mut().enumerate() {
                entry.cached = cache.lookup(before + offset, &entry.request);
            }
        }
        let use_atlas = atlas.is_some();
        // Even a mostly cached batch can contain expensive multiline
        // paragraphs. Schedule just the new requests rather than all slots.
        let pending = fresh.iter().filter(|entry| entry.cached.is_none()).count();
        let workers = (pending >= 8 && PREVIEWS.load(Ordering::Relaxed) == 0).then(|| {
            pool.get_or_init(|| {
                // A fourth layout worker raised CPU time and delayed the
                // first zoom on the dense map. Leave headroom for input.
                let count = std::thread::available_parallelism().ok()?.get().min(3);
                if count < 2 {
                    return None;
                }
                rayon::ThreadPoolBuilder::new()
                    .num_threads(count)
                    .build()
                    .ok()
            })
        });
        chunk = next_batch(batch.len(), pending, matches!(workers, Some(Some(_))));
        if let Some(Some(workers)) = workers {
            parallel_batches += 1;
            workers.install(|| {
                fresh
                    .par_iter_mut()
                    .for_each(|entry| entry.resolve(use_atlas))
            });
        } else {
            for entry in fresh.iter_mut() {
                entry.resolve(use_atlas);
            }
        }
        // Convert only new labels. Drop transient layout metadata before
        // starting the next batch and share the same font blob across runs.
        for entry in fresh {
            if let Some(hit) = &entry.cached {
                if let (Some(target), Some(run)) = (atlas.as_deref_mut(), &hit.run) {
                    target.reuse(&hit.command, run.clone());
                }
                continue;
            }
            let Some(cmd) = entry.command.as_ref() else { continue };
            let run = entry.preview.take().and_then(|layout| atlas.as_deref_mut()?.insert(cmd, *layout));
            if cache.is_some() {
                entry.retain(run);
            }
        }
        if let Some(at) = preparing {
            timing[1] += at.elapsed().as_micros();
        }
        let emitting = trace.then(std::time::Instant::now);
        for (s, id) in batch.drain(..) {
            emit(s, labels.command(id))?;
        }
        if let Some(at) = emitting {
            timing[2] += at.elapsed().as_micros();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use tracedraw_core::{Color, ShapeId, ShapeKind, TextSpan};

    #[test]
    fn parallelism_resumes_only_after_the_last_preview_finishes() {
        let active = AtomicUsize::new(0);
        let a = limit_workers(&active);
        let b = limit_workers(&active);
        assert_eq!(active.load(Ordering::Relaxed), 2);
        drop(a);
        assert_eq!(active.load(Ordering::Relaxed), 1);
        drop(b);
        assert_eq!(active.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn publication_stays_on_caller_and_finishes_before_return() {
        use std::cell::Cell;
        use std::rc::Rc;
        let caller = std::thread::current().id();
        for concurrent in [false, true] {
            let published = Rc::new(Cell::new(false));
            let build_calls = AtomicUsize::new(0);
            let result = with_publication(
                concurrent,
                || {
                    assert_eq!(caller, std::thread::current().id());
                    assert!(!published.replace(true));
                },
                || {
                    build_calls.fetch_add(1, Ordering::Relaxed);
                    Some(42)
                },
            );
            assert_eq!(result, Some(42));
            assert!(published.get());
            assert_eq!(build_calls.load(Ordering::Relaxed), 1);
            assert_eq!(with_publication(concurrent, || {}, || None), None);
        }
    }

    fn label() -> Shape {
        let mut s = Shape::new(
            ShapeId(1),
            ShapeKind::Text {
                spans: vec![TextSpan::new("Road", "Test", 10.)],
                origin: Default::default(),
                frame: None,
                align: Default::default(),
                para: Default::default(),
                on_path: None,
            },
        );
        s.stroke = None;
        s.fill = Fill::Solid(Color::BLACK);
        s
    }

    #[test]
    fn revision_cache_checks_layout_and_font_context() {
        let s = label();
        let mut labels = Labels::default();
        let slot = labels.register(&s).unwrap();
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        path.line_to((1., 1.));
        let entry = &mut labels.entries[slot];
        entry.prepare(|_| Some(Arc::new(path)));
        entry.retain(None);
        let mut cache = LabelCache::default();
        cache.begin(4, true);
        cache.slots.push(entry.cached.take());
        let mut moved = s.clone();
        moved.transform = super::super::Affine::translate((10., 20.));
        let hit = |cache: &LabelCache, shape: &Shape| {
            cache.lookup(slot, &candidate(shape).unwrap().1).is_some()
        };
        cache.begin(4, true);
        assert!(hit(&cache, &moved));
        if let ShapeKind::Text { spans, .. } = &mut moved.kind {
            spans[0].tracking_pct = 17.;
        }
        assert!(!hit(&cache, &moved));
        cache.begin(5, true);
        assert!(!hit(&cache, &s));
    }

    #[test]
    fn translated_label_shares_path_and_moves_bounds_once() {
        use super::super::{prepare_instance, Affine};
        let mut s = label();
        s.transform = Affine::translate((100., -50.));
        assert!(candidate(&s).is_some());
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        path.line_to((2., 4.));
        let base = Cmd::new(path, 0.).unwrap();
        let (cmd, style) = prepare_instance(&s, true, &mut 8, None, Some(&base)).unwrap().unwrap();
        assert!(std::ptr::eq(cmd.path(), base.path()));
        assert_eq!(style.shift, vello_extreme::kurbo::Vec2::new(100., -50.));
        assert_eq!(cmd.bounds(), base.bounds() + style.shift);
    }

    #[test]
    fn placement_reuses_layout_but_other_styles_and_new_scenes_do_not() {
        let first = label();
        let mut moved = label();
        if let ShapeKind::Text { origin, .. } = &mut moved.kind {
            origin.x = 150.;
        }
        let mut other = label();
        if let ShapeKind::Text { spans, .. } = &mut other.kind {
            spans[0].tracking_pct = 2.;
        }
        let mut labels = Labels::default();
        let slot = labels.register(&first);
        let mut path = BezPath::new();
        path.move_to((0., 0.));
        path.line_to((2., 4.));
        let path = Arc::new(path);
        labels.entries[slot.unwrap()].prepare(|_| Some(path.clone()));
        let second = labels.register(&moved);
        assert_eq!(second, slot);
        assert!(std::ptr::eq(
            labels.command(second).unwrap().path(),
            path.as_ref()
        ));
        assert!(labels.register(&other).is_none());
        let new = Labels::default();
        assert!(new.command(slot).is_none());
    }

    #[test]
    fn repeated_placements_charge_segments_even_across_batches() {
        let first = label();
        let mut labels = Labels::default();
        let mut budget = 4;
        let mut calls = 0;
        for _ in 0..3 {
            let before = labels.entries.len();
            let id = labels.register(&first);
            for entry in &mut labels.entries[before..] {
                entry.prepare(|_| {
                    calls += 1;
                    let mut path = BezPath::new();
                    path.move_to((0., 0.));
                    path.line_to((2., 4.));
                    Some(Arc::new(path))
                });
            }
            let available = budget >= 2;
            let result = super::super::prepare_instance(
                &first,
                false,
                &mut budget,
                None,
                labels.command(id),
            );
            assert_eq!(result.flatten().is_some(), available);
        }
        assert_eq!(calls, 1);
        assert_eq!(budget, 0);
    }
    #[test]
    fn batches_grow_only_for_parallel_repeated_placements() {
        assert_eq!(next_batch(BATCH, 64, false), BATCH);
        assert_eq!(next_batch(BATCH, 0, true), BATCH);
        assert_eq!(next_batch(BATCH, 240, true), BATCH);
        assert_eq!(next_batch(BATCH, 64, true), BATCH * 2);
        assert_eq!(next_batch(BATCH * 4, 128, true), BATCH * 4);
    }

    #[test]
    fn abandoned_scene_stops_before_the_next_batch() {
        let shape = label();
        let count = std::cell::Cell::new(0usize);
        let result = visit(
            std::iter::repeat_n(&shape, BATCH + 1),
            None,
            None,
            &|| count.get() < BATCH,
            |_, _| {
                count.set(count.get() + 1);
                Some(())
            },
        );
        assert!(result.is_none());
        assert_eq!(count.get(), BATCH);
    }

    #[test]
    fn preserve_document_order_and_stop_on_budget_failure() {
        let shapes = (0..BATCH * 2)
            .map(|i| {
                let mut s = label();
                s.id = ShapeId(i as u64);
                s.transform = super::super::Affine::scale(2.);
                assert!(candidate(&s).is_none());
                s
            })
            .collect::<Vec<_>>();
        let mut count = 0;
        let done = visit(shapes.iter(), None, None, &|| true, |s, path| {
            assert_eq!(s.id, ShapeId(count));
            assert!(path.is_none());
            count += 1;
            (count < BATCH as u64 + 2).then_some(())
        });
        assert!(done.is_none());
        assert_eq!(count, BATCH as u64 + 2);
    }

    /// Run once per process with TRACEDRAW_SCENE_GEOMETRY=0 and =1.
    /// Real layout requires a host that installs the shared font provider.
    #[test]
    #[ignore = "Requires TRACEDRAW_MAP_FIXTURE"]
    fn map_scene_geometry_time() {
        use super::super::{Document, MapScene};
        let bytes = std::fs::read(std::env::var_os("TRACEDRAW_MAP_FIXTURE").unwrap()).unwrap();
        let doc = Document::from_tdraw_bytes(&bytes).unwrap();
        drop(bytes);
        let start = std::time::Instant::now();
        let mut suffix = start;
        let scene = MapScene::new_with_underlay(&doc, doc.pages[0].id, |_| {
            suffix = std::time::Instant::now();
        })
        .unwrap();
        let end = std::time::Instant::now();
        let commands = scene.index.commands();
        assert_eq!(commands.len(), 80_100);
        let segments: usize = commands.iter().map(|cmd| cmd.path().elements().len()).sum();
        let shifted = scene
            .styles
            .iter()
            .filter(|s| s.shift != vello_extreme::kurbo::Vec2::ZERO)
            .count();
        eprintln!(
            "geometry={:?} total={:?} suffix={:?} segments={segments} labels={shifted}",
            std::env::var_os("TRACEDRAW_SCENE_GEOMETRY"),
            end - start,
            end - suffix
        );
    }
}
