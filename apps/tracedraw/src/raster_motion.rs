//! One camera sample per frame, shared by sharp tiles and the backdrop.
use super::View;
use egui::{Rect, Vec2};

#[derive(Default)]
pub(super) struct PanMotion {
    sample: Option<(View, Rect, f64)>,
    /// Render margin. Kept when stationary to avoid changing the request.
    pub(super) lead: Vec2,
    /// One measured step in screen points, before clipping to the margin.
    pub(super) step: Vec2,
    /// Stable motion only, clipped to the current backing surface.
    pub(super) prediction: Vec2,
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fixed_direction: Vec2,
}

impl PanMotion {
    // The sharp reserve looks at most two steps ahead. A single lower
    // resolution crop covers the leading edge one step beyond that.
    pub(super) const RESERVE_STEPS: f32 = 2.;

    pub(super) fn axis(direction: Vec2) -> Vec2 {
        // Trim drift before saturation, never trim visible pixels.
        let floor = direction.x.abs().max(direction.y.abs()) * 0.125;
        let axis = |d: f32| if d.abs() < floor { 0.0 } else { d };
        egui::vec2(axis(direction.x), axis(direction.y))
    }

    fn sample(&mut self, view: &View, rect: Rect, now: f64) -> Option<(Vec2, f64)> {
        let (old, previous, time) = self.sample.replace((*view, rect, now))?;
        (old.zoom == view.zoom && previous == rect && now >= time)
            .then(|| (old.origin - view.origin, now - time))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn predicts(&self, view: &View, rect: Rect, now: f64) -> bool {
        self.prediction != Vec2::ZERO && self.sample.is_some_and(|(s, r, t)| {
            t == now && r == rect && s.zoom == view.zoom && s.origin == view.origin
        })
    }

    pub(super) fn observe(
        &mut self, view: &View, viewport: Rect, now: f64, last_seconds: f64,
        zooming: bool, extend_diagonal: bool,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        { self.fixed_direction = Vec2::ZERO; }
        let last = std::mem::take(&mut self.step);
        self.prediction = Vec2::ZERO;
        let Some((delta, elapsed)) = self.sample(view, viewport, now).filter(|_| !zooming) else {
            self.lead = Vec2::ZERO;
            return;
        };
        if delta == Vec2::ZERO { return; }
        // A new, disjoint view has no leading edge in common with the old
        // one. Do not spend its first render on the far side of the jump.
        if !delta.is_finite() || delta.x.abs() >= viewport.width()
            || delta.y.abs() >= viewport.height()
        {
            self.lead = Vec2::ZERO;
            return;
        }
        let dt = elapsed.clamp(1. / 120., 0.10);
        let steps = ((last_seconds + dt).clamp(0.05, 0.20) / dt) as f32;
        let step = Self::axis(delta);
        self.lead = step * steps;
        // A jump, a turn or a pause must not predict the next viewport.
        if elapsed > 0.12 || step.length_sq() < 1.
            || step.length_sq() >= viewport.size().length_sq() * 0.0625
        {
            return;
        }
        self.step = step;
        if last.dot(step) > 0.90 * last.length() * step.length()
            && last.x * step.x >= 0. && last.y * step.y >= 0.
        {
            self.prediction = if extend_diagonal && step.x != 0. && step.y != 0. {
                step * steps.clamp(1.35, Self::RESERVE_STEPS)
            } else { step };
        }
    }

    pub(super) fn backing(&mut self, viewport: Rect, margin: f32, reserve: f32) -> Rect {
        let limit = Vec2::splat((reserve - margin).max(0.));
        self.lead = self.lead.clamp(-limit, limit);
        let mut rect = viewport.expand(margin);
        rect.min += self.lead.min(Vec2::ZERO);
        rect.max += self.lead.max(Vec2::ZERO);
        self.prediction = self.prediction.clamp(rect.min - viewport.min, rect.max - viewport.max);
        rect
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn fixed_target(
        &mut self, view: &View, viewport: Rect, sheet: Rect, now: f64, ppp: f32,
    ) -> (Option<Rect>, bool) {
        // A fixed sheet has its own margins. Do not carry a rolling
        // forecast across a switch of backing mode in either direction.
        self.step = Vec2::ZERO;
        self.prediction = Vec2::ZERO;
        self.lead = Vec2::ZERO;
        let Some((delta, _)) = self.sample(view, viewport, now).filter(|&(_, dt)| dt <= 0.25) else {
            self.fixed_direction = Vec2::ZERO;
            return (Some(viewport), false);
        };
        let margin = (sheet.size() - viewport.size()) * 0.25;
        let axis = |d: f32, m: f32| if d.abs() * ppp >= 0.5 {
            d.signum() * m.clamp(0., 320. / ppp)
        } else { 0. };
        let direction = egui::vec2(axis(delta.x, margin.x), axis(delta.y, margin.y));
        if direction == Vec2::ZERO { return (Some(viewport), false); }
        let old = std::mem::replace(&mut self.fixed_direction, direction);
        let reversed = old.x * direction.x < 0. || old.y * direction.y < 0.;
        (Some(viewport.translate(direction)), reversed)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn both_consumers_require_the_current_camera_and_frame() {
        let mut motion = PanMotion::default();
        let mut view = View::default();
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(3408., 1893.));
        let step = egui::vec2(179., -306.);
        for t in [0., 0.02, 0.04] {
            view.pan(-step);
            motion.observe(&view, viewport, t, 0.09, false, true);
            motion.backing(viewport, 64., 320.);
        }
        assert!(motion.predicts(&view, viewport, 0.04));
        assert_eq!(motion.step, step);
        assert_eq!(motion.prediction, egui::vec2(320., -320.));
        assert!(!motion.predicts(&view, viewport, 0.05));
        assert!(!motion.predicts(&view, viewport.expand(1.), 0.04));
        view.pan(-step);
        assert!(!motion.predicts(&view, viewport, 0.04));
    }

    #[test]
    fn fixed_sheet_does_not_republish_a_rolling_forecast() {
        let mut motion = PanMotion::default();
        let mut view = View::default();
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900., 600.));
        let sheet = viewport.expand(64.);
        let step = egui::vec2(16., 5.);
        for t in [0., 0.02, 0.04] {
            view.pan(-step);
            motion.observe(&view, viewport, t, 0.03, false, false);
        }
        assert!(motion.predicts(&view, viewport, 0.04));
        view.pan(-step);
        let (target, reversed) = motion.fixed_target(&view, viewport, sheet, 0.06, 1.);
        assert_eq!(target, Some(viewport.translate(Vec2::splat(32.))));
        assert!(!reversed);
        assert!(!motion.predicts(&view, viewport, 0.06));
        view.pan(step);
        assert!(motion.fixed_target(&view, viewport, sheet, 0.08, 1.).1);
        view.pan(-step);
        motion.observe(&view, viewport, 0.10, 0.03, false, false);
        assert!(!motion.predicts(&view, viewport, 0.10));
    }
}
