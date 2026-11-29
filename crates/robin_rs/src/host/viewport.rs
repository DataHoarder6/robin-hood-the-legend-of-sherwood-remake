//! Client-local camera and touch motion.
use super::*;
use std::f32::consts::{FRAC_PI_4, FRAC_PI_8};

/// Player-facing zoom ladder. The three original levels are stops; the values
/// between them give the wheel, the zoom keys and the gamepad finer steps
/// without changing the renderer or the engine's three-level director camera.
pub const ZOOM_STOPS: [f32; 9] = [0.5, 0.625, 0.75, 0.875, 1.0, 1.25, 1.5, 1.75, 2.0];

/// The zoom levels the original game shipped with. The HUD zoom buttons jump
/// between these, skipping the ladder stops in between.
pub const ORIGINAL_ZOOM_LEVELS: [f32; 3] = [0.5, 1.0, 2.0];

pub const MIN_ZOOM: f32 = 0.5;
pub const MAX_ZOOM: f32 = 2.0;

/// Direction of a zoom request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomDirection {
    In,
    Out,
}

/// A zoom value within this distance of a ladder stop is that stop. Pinch
/// zoom leaves arbitrary values, and the wheel must still find the next stop
/// rather than skip over an exact one.
const STOP_EPSILON: f32 = 0.001;

/// Host-local viewport state. This is deliberately outside
/// `robin_engine`: screen size, mouse anchoring, render culling, and
/// local scroll/zoom are presentation concerns and may differ on every
/// multiplayer peer.
#[derive(Debug, Clone)]
pub struct ViewportState {
    pub view_position: MapPoint,
    pub old_view_position: MapPoint,
    pub zoom_factor: f32,
    pub old_zoom_factor: f32,
    pub screen_size: ScreenSize,
    pub level_size: MapSize,
    /// The zoom the player last chose. A scripted camera may move the view and
    /// change the zoom; this is what the viewport returns to when the director
    /// releases the view.
    player_zoom_factor: f32,
    touch_motion: TouchCameraMotion,
    /// In-flight scripted pan: the director owns the target and its timing,
    /// the host owns the path from the view the player was actually looking at.
    director_slide: Option<DirectorSlide>,
    /// Presentation state captured the frame a cutscene takes the camera.
    cutscene_view: Option<(MapPoint, f32)>,
    /// Whether ordinary selection may pan the view to reveal an off-screen
    /// PC (XAG 117). Enabled by default; players can switch it off.
    ensure_selection_on_screen: bool,
    /// Requested angle, in radians. Host-only: no engine state depends on it.
    camera_angle: f32,
    /// Compass heading, in radians, stepped by the second rotation control.
    /// Composed with `camera_angle` into one angle for every renderer consumer.
    compass_heading: f32,
    /// Rendered angle, eased towards `camera_angle` between frames.
    display_angle: f32,
    saved_camera_angle: Option<f32>,
    /// Position on the 24-step direction ring; one step is 15°. `0` is the
    /// shipped orientation, every other step a host-only presentation choice.
    direction_step: u8,
    /// Exact camera state captured when leaving step 0, restored on return.
    // Boxed: this tuple is duplicated in the production frontend assembly
    // future, whose construction has a hard 32 KiB stack budget.
    saved_direction_camera: Option<Box<(MapPoint, MapPoint, f32, f32, f32, f32, f32, f32)>>,
    last_rotation_ms: Option<u32>,
    /// Uptime at which the angle readout stops showing. Host-only.
    readout_until_ms: Option<u32>,
}

/// Whether the transient angle readout should be drawn at `now_ms`.
pub(crate) fn rotation_readout_visible(now_ms: u32, until_ms: Option<u32>) -> bool {
    until_ms.is_some_and(|until| now_ms < until)
}

#[derive(Debug, Clone, Copy)]
struct DirectorSlide {
    target: MapPoint,
    engine_from: MapPoint,
    host_from: MapPoint,
}

/// Fraction of the director's pan completed, read from its deterministic
/// cursor. The host uses it to travel the same distance over the same ticks.
fn director_slide_progress(slide: &DirectorSlide, current: MapPoint) -> f32 {
    let dx = slide.target.x - slide.engine_from.x;
    let dy = slide.target.y - slide.engine_from.y;
    let (span, moved) = if dx.abs() >= dy.abs() {
        (dx, current.x - slide.engine_from.x)
    } else {
        (dy, current.y - slide.engine_from.y)
    };
    if span.abs() < f32::EPSILON {
        1.0
    } else {
        (moved / span).clamp(0.0, 1.0)
    }
}

/// Host-only touch-camera state. Velocities are expressed in screen pixels
/// per second so momentum feels consistent at every zoom level.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
struct TouchCameraMotion {
    transform_active: bool,
    velocity_x: f32,
    velocity_y: f32,
    last_inertia_ms: u32,
}

impl ViewportState {
    pub fn new(screen_width: f32, screen_height: f32) -> Self {
        Self {
            view_position: MapPoint::ZERO,
            old_view_position: MapPoint::ZERO,
            zoom_factor: 1.0,
            old_zoom_factor: 1.0,
            screen_size: ScreenSize::new(screen_width, screen_height),
            level_size: MapSize::ZERO,
            player_zoom_factor: 1.0,
            touch_motion: TouchCameraMotion::default(),
            director_slide: None,
            cutscene_view: None,
            ensure_selection_on_screen: true,
            camera_angle: 0.0,
            compass_heading: 0.0,
            display_angle: 0.0,
            saved_camera_angle: None,
            direction_step: 0,
            saved_direction_camera: None,
            last_rotation_ms: None,
            readout_until_ms: None,
        }
    }

    /// Camera for a presentation-only world-space scene, such as the
    /// walkable Sherwood Hall of Deeds. Unlike a mission camera this never
    /// reads simulation state; the caller advances the focus as the visitor
    /// walks and re-centres it each frame.
    pub fn for_presentation_world(
        screen: ScreenSize,
        level: MapSize,
        focus: MapPoint,
        zoom: f32,
    ) -> Self {
        let mut viewport = Self::new(screen.x, screen.y);
        viewport.set_level_size(level.x, level.y);
        viewport.zoom_factor = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        viewport.old_zoom_factor = viewport.zoom_factor;
        viewport.player_zoom_factor = viewport.zoom_factor;
        viewport.center_on_point(focus);
        viewport
    }

    pub fn set_screen_size(&mut self, width: f32, height: f32) {
        self.screen_size = ScreenSize::new(width, height);
        self.clip_view();
    }

    pub fn set_level_size(&mut self, width: f32, height: f32) {
        self.level_size = MapSize::new(width, height);
        self.clip_view();
    }

    /// Requested camera angle, in radians.
    pub fn camera_angle(&self) -> f32 {
        self.camera_angle
    }

    /// Angle currently used by every renderer transform.
    pub fn display_angle(&self) -> f32 {
        self.display_angle
    }

    /// Compass heading, in radians, normalised to `[0, 2π)`.
    pub fn compass_heading(&self) -> f32 {
        self.compass_heading
    }

    /// The one composed angle every renderer and picking consumer uses.
    pub fn effective_angle(&self) -> f32 {
        self.camera_angle + self.compass_heading
    }

    /// Step the world compass heading by 15°, wrapping at a full turn.
    /// Unlike the ±45° view rotation this is never refused by the crispness
    /// cap: the whole point is to reach every direction.
    pub fn rotate_heading(&mut self, steps: i8) -> bool {
        let step = std::f32::consts::PI / 12.0;
        let full_turn = 2.0 * std::f32::consts::PI;
        let mut next = (self.compass_heading + f32::from(steps) * step).rem_euclid(full_turn);
        // Fifteen degrees times 24 must read as exactly north, not as `2π`
        // with a floating-point remainder.
        if next.abs() < 1e-5 || (next - full_turn).abs() < 1e-5 {
            next = 0.0;
        }
        if (next - self.compass_heading).abs() < f32::EPSILON {
            return false;
        }
        self.compass_heading = next;
        true
    }

    /// Angle quantised to the sprite's 22.5° view frames, wrapped mod 16 so a
    /// full compass turn keeps reusing the same 16 direction rows.
    ///
    /// Sprite rows snap to the composed angle; only terrain/screen geometry
    /// eases between frames.
    pub fn camera_steps(&self) -> i8 {
        let raw = (self.effective_angle() / FRAC_PI_8).round() as i16;
        let wrapped = raw.rem_euclid(16);
        if wrapped >= 8 {
            (wrapped - 16) as i8
        } else {
            wrapped as i8
        }
    }

    pub fn playfield_center(&self) -> ScreenPoint {
        ScreenPoint::new(
            self.screen_size.x * 0.5,
            (self.screen_size.y - PANNEL_HEIGHT) * 0.5,
        )
    }

    pub(crate) fn camera_rotation(&self) -> CameraRotation {
        CameraRotation::new(self.display_angle, self.screen_size)
    }

    /// Rotate by whole sprite-view steps, clamped to ±45°.
    pub fn rotate_by(&mut self, steps: i8) -> bool {
        let next = (self.camera_angle + f32::from(steps) * FRAC_PI_8).clamp(-FRAC_PI_4, FRAC_PI_4);
        if (next - self.camera_angle).abs() < f32::EPSILON {
            return false;
        }
        if self.level_size.x <= 0.0
            || self.level_size.y <= 0.0
            || !rotation_step_allowed(self.screen_size, self.level_size, next)
        {
            return false;
        }
        self.camera_angle = next;
        self.apply_rotation_constraints();
        true
    }

    pub fn reset_rotation(&mut self) -> bool {
        let changed =
            self.camera_angle != 0.0 || self.compass_heading != 0.0 || self.display_angle != 0.0;
        self.camera_angle = 0.0;
        self.compass_heading = 0.0;
        self.display_angle = 0.0;
        self.saved_camera_angle = None;
        self.last_rotation_ms = None;
        self.readout_until_ms = None;
        self.apply_rotation_constraints();
        changed
    }

    /// Position on the 24-step direction ring (one step = 15°). Host-only.
    pub fn direction_step(&self) -> u8 {
        self.direction_step
    }

    /// Add signed steps modulo 24, so the player can turn in either direction
    /// through a whole turn. Leaving step 0 captures the exact camera tuple;
    /// returning to step 0 restores it, including the interpolator endpoints
    /// the presentation pass reads. Host-only: no engine state, no GameAction.
    pub fn step_direction(&mut self, delta: i8) {
        let from = self.direction_step;
        // Widen before adding: any i8 delta combined with a step in 0..24
        // must wrap on the ring, never overflow the arithmetic type.
        let to = (i16::from(from) + i16::from(delta)).rem_euclid(24) as u8;
        if to == from {
            return;
        }
        if from == 0 {
            self.saved_direction_camera = Some(Box::new((
                self.view_position,
                self.old_view_position,
                self.zoom_factor,
                self.old_zoom_factor,
                self.player_zoom_factor,
                self.camera_angle,
                self.compass_heading,
                self.display_angle,
            )));
        } else if to == 0 {
            let saved = self
                .saved_direction_camera
                .take()
                .expect("direction step left 0 without a saved camera");
            self.view_position = saved.0;
            self.old_view_position = saved.1;
            self.zoom_factor = saved.2;
            self.old_zoom_factor = saved.3;
            self.player_zoom_factor = saved.4;
            self.camera_angle = saved.5;
            self.compass_heading = saved.6;
            self.display_angle = saved.7;
        }
        self.direction_step = to;
    }

    /// Show the angle readout for a short time after a rotation input.
    pub fn set_rotation_readout(&mut self, now_ms: u32) {
        self.readout_until_ms = Some(now_ms.saturating_add(1200));
    }

    pub fn rotation_readout_until(&self) -> Option<u32> {
        self.readout_until_ms
    }

    /// Ease the rendered angle towards the requested one.
    pub fn advance_rotation(&mut self, now_ms: u32) {
        let dt = self
            .last_rotation_ms
            .map_or(0, |last| now_ms.saturating_sub(last));
        self.last_rotation_ms = Some(now_ms);
        let factor = 1.0 - (-(dt as f32) / 150.0).exp();
        let target = self.effective_angle();
        self.display_angle += (target - self.display_angle) * factor;
        if (target - self.display_angle).abs() < 0.001 {
            self.display_angle = target;
        }
        self.clip_view();
    }

    fn apply_rotation_constraints(&mut self) {
        let needed = self.rotation_min_zoom();
        if needed > self.zoom_factor {
            self.zoom_factor = needed;
        }
        self.clip_view();
    }

    pub fn center_on_point(&mut self, point: MapPoint) {
        self.view_position = MapPoint::new(
            (point.x - self.screen_size.x / (2.0 * self.zoom_factor)).floor(),
            (point.y - self.screen_size.y / (2.0 * self.zoom_factor)).floor(),
        );
        self.clip_view();
    }

    /// Pan just enough to bring `point` inside the visible view, leaving the
    /// camera untouched when it is already on screen.
    ///
    /// This is the selection-driven motion allowed by XAG 117: never a
    /// hard-centre, always disable-able, and a no-op for an on-screen
    /// target.  The bottom panel is excluded from the visible height to
    /// match [`Self::clip_view`].
    pub fn ensure_on_screen(&mut self, point: MapPoint) {
        if !self.ensure_selection_on_screen {
            return;
        }
        let view_w = self.screen_size.x / self.zoom_factor;
        let view_h = (self.screen_size.y - PANNEL_HEIGHT) / self.zoom_factor;
        let right = self.view_position.x + view_w;
        let bottom = self.view_position.y + view_h;

        let mut x = self.view_position.x;
        if point.x < x {
            x = point.x;
        } else if point.x > right {
            x = point.x - view_w;
        }
        let mut y = self.view_position.y;
        if point.y < y {
            y = point.y;
        } else if point.y > bottom {
            y = point.y - view_h;
        }
        if x != self.view_position.x || y != self.view_position.y {
            self.view_position = MapPoint::new(x, y);
            self.clip_view();
        }
    }

    /// Enable or disable selection-driven ensure-on-screen panning.
    pub fn set_ensure_selection_on_screen(&mut self, enabled: bool) {
        self.ensure_selection_on_screen = enabled;
    }

    /// Apply scripted motion from the local view. Merely locking input must
    /// not restore the stale shared view left by an earlier cutscene.
    pub fn advance_director_camera(
        &mut self,
        before: engine_api::DirectorCameraFrame,
        after: engine_api::DirectorCameraFrame,
        view_size: ScreenSize,
    ) {
        if !before.owns_view && !after.owns_view {
            return;
        }
        if !before.owns_view && after.owns_view {
            self.cutscene_view = Some((self.view_position, self.zoom_factor));
        }
        if after.owns_view {
            self.saved_camera_angle.get_or_insert(self.camera_angle);
            self.camera_angle = 0.0;
            // Authored framing owns the whole view: the compass heading is
            // reset while the cutscene runs and is not restored on release.
            self.compass_heading = 0.0;
            self.display_angle = 0.0;
        } else if before.owns_view {
            let saved = self.saved_camera_angle.take();
            if let Some(saved) = saved {
                self.camera_angle = saved;
                self.display_angle = saved;
                self.apply_rotation_constraints();
            }
        }
        let released = before.owns_view && !after.owns_view;
        if before.zoom_factor != after.zoom_factor {
            // Script zooms retain the local focal point until a pan or jump
            // explicitly chooses a new one.
            self.zoom_by(after.zoom_factor / self.zoom_factor, None);
        }

        let target = after.slide_target.or_else(|| {
            before
                .slide_target
                .filter(|target| *target == after.view_position)
        });
        let mut jumped = false;
        if let Some(target) = target {
            // A new target rebases the pan onto the view the player has now;
            // later segments chain off the previous segment's end pose.
            if self
                .director_slide
                .is_none_or(|slide| slide.target != target)
            {
                self.director_slide = Some(DirectorSlide {
                    target,
                    engine_from: after.view_position,
                    host_from: self.view_position,
                });
            }
            let slide = self.director_slide.unwrap();
            let progress = director_slide_progress(&slide, after.view_position);
            let shift_x = (view_size.x - self.screen_size.x) / (2.0 * after.zoom_factor);
            let shift_y = (view_size.y - self.screen_size.y) / (2.0 * after.zoom_factor);
            self.old_view_position = self.view_position;
            self.view_position = MapPoint::new(
                slide.host_from.x + (target.x + shift_x - slide.host_from.x) * progress,
                slide.host_from.y + (target.y + shift_y - slide.host_from.y) * progress,
            );
        } else {
            // No pan: an explicit jump or a follow update adopts the framing.
            jumped = before.zoom_factor == after.zoom_factor
                && self
                    .director_slide
                    .is_none_or(|slide| after.view_position != slide.target)
                && after.view_position != before.view_position;
            self.director_slide = None;
            if jumped {
                self.adopt_director_camera(after.view_position, view_size, after.zoom_factor);
            }
        }

        if before.owns_view && !after.owns_view {
            self.director_slide = None;
            if jumped {
                // An authored jump back is intent; it wins over the restore.
                self.cutscene_view = None;
            } else if let Some((view, zoom)) = self.cutscene_view.take() {
                // Teleport, not a glide: the presentation interpolator reads
                // `old_view_position`, so both endpoints must be the restore.
                self.old_view_position = view;
                self.old_zoom_factor = zoom;
                self.view_position = view;
                self.zoom_factor = zoom;
                // The pre-cutscene zoom was the player's choice. Keep the
                // ladder's hand-back rule in step with the restored camera:
                // without this the release would jump to the last wheel stop.
                self.player_zoom_factor = zoom;
            }
        }

        if released {
            // The script is done with the camera: hand it back at the zoom the
            // player chose, keeping the focal point it left behind.
            self.zoom_to(self.player_zoom_factor, None);
        }
        self.apply_rotation_constraints();
    }

    /// Mirror the shared script/director camera for an explicit placement.
    ///
    /// The director camera is deterministic shared state, so the engine
    /// frames its focal point inside a fixed virtual view (`view_size`)
    /// rather than any peer's canvas. Shift the top-left by half the size
    /// difference so that same focal point lands in the centre of this
    /// host's (possibly widescreen) view. The shift is exactly zero when
    /// both sizes agree, which keeps the classic 1024x768 path bit-identical.
    pub fn adopt_director_camera(
        &mut self,
        view_position: MapPoint,
        view_size: ScreenSize,
        zoom_factor: f32,
    ) {
        assert!(
            zoom_factor.is_finite() && zoom_factor > 0.0,
            "director camera supplied invalid zoom factor {zoom_factor}"
        );
        self.saved_camera_angle.get_or_insert(self.camera_angle);
        self.camera_angle = 0.0;
        self.display_angle = 0.0;
        self.old_view_position = self.view_position;
        self.old_zoom_factor = self.zoom_factor;
        self.zoom_factor = zoom_factor;
        let shift_x = (view_size.x - self.screen_size.x) / (2.0 * zoom_factor);
        let shift_y = (view_size.y - self.screen_size.y) / (2.0 * zoom_factor);
        self.view_position = MapPoint::new(view_position.x + shift_x, view_position.y + shift_y);
        self.clip_view();
    }

    pub fn sound_listen_point(&self) -> MapPoint {
        MapPoint::new(
            self.view_position.x + self.screen_size.x * 0.5 / self.zoom_factor,
            self.view_position.y + (self.screen_size.y - PANNEL_HEIGHT) * 0.5 / self.zoom_factor,
        )
    }

    pub fn scroll_by(&mut self, delta: ScreenVec) {
        self.old_view_position = self.view_position;
        self.view_position.x += delta.x / self.zoom_factor;
        self.view_position.y += delta.y / self.zoom_factor;
        self.clip_view();
    }

    /// Place a host-local follow camera so a map point remains at a chosen
    /// screen anchor. This is presentation state and must not feed the
    /// deterministic director camera.
    pub fn follow_map_point(&mut self, point: MapPoint, anchor: ScreenPoint) {
        self.old_view_position = self.view_position;
        self.view_position = MapPoint::new(
            point.x - anchor.x / self.zoom_factor,
            point.y - anchor.y / self.zoom_factor,
        );
        self.clip_view();
    }

    /// Zoom floor imposed by the current rotation, or zero at angle zero.
    fn rotation_min_zoom(&self) -> f32 {
        if self.camera_angle == 0.0 || self.level_size.x <= 0.0 || self.level_size.y <= 0.0 {
            return 0.0;
        }
        minimum_zoom(self.screen_size, self.level_size, self.camera_angle)
    }

    pub fn zoom_by(&mut self, factor: f32, mouse_screen: Option<ScreenPoint>) {
        // Angle zero keeps the player's ladder range. A rotated view may need
        // more than MAX_ZOOM on a small level, and must not zoom back below
        // what keeps its corners covered.
        let needed = self.rotation_min_zoom();
        let (lower, upper) = if needed == 0.0 {
            (MIN_ZOOM, MAX_ZOOM)
        } else {
            (MIN_ZOOM.max(needed), MAX_ZOOM.max(needed))
        };
        let next = (self.zoom_factor * factor).clamp(lower, upper);
        self.zoom_to(next, mouse_screen);
    }

    /// One notch of the player zoom ladder, anchored at the mouse when the
    /// caller has one. A stop the map cannot fill is refused, which is the
    /// host-side form of the original's "you cannot zoom out past the map".
    pub fn zoom_step(&mut self, direction: ZoomDirection, anchor: Option<ScreenPoint>) {
        let Some(next) = self.next_stop(direction) else {
            return;
        };
        self.zoom_to(next, anchor);
        self.player_zoom_factor = next;
    }

    /// The HUD zoom buttons jump between the original levels, skipping the
    /// ladder stops. The jump is anchored at the screen centre so a large
    /// change cannot fling the view towards a corner cursor.
    pub fn zoom_to_original_level(&mut self, direction: ZoomDirection) {
        let Some(next) = self.next_original_level(direction) else {
            return;
        };
        self.zoom_to(next, None);
        self.player_zoom_factor = next;
    }

    /// Whether [`Self::zoom_step`] would move the camera.
    pub fn can_zoom_step(&self, direction: ZoomDirection) -> bool {
        self.next_stop(direction).is_some()
    }

    fn next_stop(&self, direction: ZoomDirection) -> Option<f32> {
        let current = self.effective_zoom();
        let next = match direction {
            ZoomDirection::In => ZOOM_STOPS.iter().copied().find(|stop| *stop > current),
            ZoomDirection::Out => ZOOM_STOPS
                .iter()
                .rev()
                .copied()
                .find(|stop| *stop < current),
        }?;
        self.view_fits(next).then_some(next)
    }

    fn next_original_level(&self, direction: ZoomDirection) -> Option<f32> {
        let current = self.effective_zoom();
        let next = match direction {
            ZoomDirection::In => ORIGINAL_ZOOM_LEVELS
                .iter()
                .copied()
                .find(|level| *level > current),
            ZoomDirection::Out => ORIGINAL_ZOOM_LEVELS
                .iter()
                .rev()
                .copied()
                .find(|level| *level < current),
        }?;
        self.view_fits(next).then_some(next)
    }

    /// Pinch zoom leaves arbitrary values; treat one within [`STOP_EPSILON`]
    /// of a stop as that stop so the ladder does not skip over it.
    fn effective_zoom(&self) -> f32 {
        ZOOM_STOPS
            .iter()
            .copied()
            .find(|stop| (*stop - self.zoom_factor).abs() < STOP_EPSILON)
            .unwrap_or(self.zoom_factor)
    }

    /// Whether the level covers the whole view at `zoom`. Mirrors the engine's
    /// `is_zoom_down_possible` rule against the host's own canvas, using the
    /// same minimum-zoom coverage rule that caps the rotation step: at an
    /// angle, the rotated playfield needs more zoom than the unrotated one, and
    /// a stop below that floor would expose un-baked pixels.
    fn view_fits(&self, zoom: f32) -> bool {
        if self.level_size.x <= 0.0 || self.level_size.y <= 0.0 {
            return false;
        }
        minimum_zoom(self.screen_size, self.level_size, self.effective_angle()) <= zoom
    }

    fn zoom_to(&mut self, next: f32, anchor: Option<ScreenPoint>) {
        let next = next.clamp(MIN_ZOOM, MAX_ZOOM);
        if (next - self.zoom_factor).abs() < f32::EPSILON {
            return;
        }
        let anchor = anchor.unwrap_or_else(|| {
            ScreenPoint::new(self.screen_size.x * 0.5, self.screen_size.y * 0.5)
        });
        // The anchor is a screen pixel; view_position lives in unrotated map
        // space. Undo the playfield rotation before using it as an offset, or
        // every zoom step slides the map point under the cursor away.
        let unrotated = self.camera_rotation().screen_inverse(anchor);
        let before = self.screen_to_map_unchecked(anchor);
        self.old_zoom_factor = self.zoom_factor;
        self.zoom_factor = next;
        self.view_position = MapPoint::new(
            before.x - unrotated.x / self.zoom_factor,
            before.y - unrotated.y / self.zoom_factor,
        );
        self.apply_rotation_constraints();
        self.clip_view();
    }

    /// Begin a two-finger camera transform after the gameplay layer has
    /// decided whether both fingers originated in the world viewport.
    pub fn begin_touch_transform(&mut self, accepted: bool) {
        self.touch_motion = TouchCameraMotion {
            transform_active: accepted,
            ..TouchCameraMotion::default()
        };
    }

    /// Atomically apply centroid translation and pinch scaling. The map point
    /// beneath the previous centroid remains beneath the current centroid,
    /// avoiding the order-dependent wobble caused by separate pan/zoom calls.
    pub fn apply_touch_transform(
        &mut self,
        centroid: ScreenPoint,
        pan: ScreenVec,
        scale: f32,
    ) -> bool {
        if !self.touch_motion.transform_active {
            return false;
        }
        if !scale.is_finite()
            || scale <= 0.0
            || !centroid.x.is_finite()
            || !centroid.y.is_finite()
            || !pan.x.is_finite()
            || !pan.y.is_finite()
        {
            tracing::warn!(?centroid, ?pan, scale, "ignored non-finite touch transform");
            return false;
        }

        let previous_centroid = ScreenPoint::new(centroid.x - pan.x, centroid.y - pan.y);
        let anchor = self.screen_to_map_unchecked(previous_centroid);
        let unrotated = self.camera_rotation().screen_inverse(centroid);
        // A rotated playfield needs a larger zoom to stay inside the baked
        // level. Apply the same crispness rule as `zoom_by` before placing the
        // anchor, so a pinch cannot drop below the floor and expose edges.
        let needed = self.rotation_min_zoom();
        let floor = MIN_ZOOM.max(needed).min(MAX_ZOOM);
        self.old_view_position = self.view_position;
        self.old_zoom_factor = self.zoom_factor;
        self.zoom_factor = (self.zoom_factor * scale).clamp(floor, MAX_ZOOM);
        self.view_position = MapPoint::new(
            anchor.x - unrotated.x / self.zoom_factor,
            anchor.y - unrotated.y / self.zoom_factor,
        );
        self.player_zoom_factor = self.zoom_factor;
        self.clip_view();
        true
    }

    pub fn end_touch_transform(&mut self, velocity: ScreenVec, cancelled: bool, now_ms: u32) {
        const MAX_INERTIA_SPEED: f32 = 5_000.0;

        if !self.touch_motion.transform_active {
            self.touch_motion = TouchCameraMotion::default();
            return;
        }
        self.touch_motion.transform_active = false;
        if cancelled || !velocity.x.is_finite() || !velocity.y.is_finite() {
            self.touch_motion.velocity_x = 0.0;
            self.touch_motion.velocity_y = 0.0;
        } else {
            self.touch_motion.velocity_x = velocity.x;
            self.touch_motion.velocity_y = velocity.y;
            let speed = velocity.x.hypot(velocity.y);
            if speed > MAX_INERTIA_SPEED {
                let scale = MAX_INERTIA_SPEED / speed;
                self.touch_motion.velocity_x *= scale;
                self.touch_motion.velocity_y *= scale;
            }
        }
        self.touch_motion.last_inertia_ms = now_ms;
    }

    pub fn cancel_touch_motion(&mut self) {
        self.touch_motion = TouchCameraMotion::default();
    }

    /// Advance hard-clamped pan inertia using wall time. Returns whether the
    /// camera moved, allowing future display-rate render loops to skip static
    /// recomposition without coupling momentum to the 25 Hz simulation.
    pub fn advance_touch_inertia(&mut self, now_ms: u32) -> bool {
        const DECAY_PER_SECOND: f32 = 6.5;
        const STOP_SPEED: f32 = 18.0;
        const MAX_STEP_SECONDS: f32 = 0.050;

        if self.touch_motion.transform_active {
            self.touch_motion.last_inertia_ms = now_ms;
            return false;
        }
        let speed = self
            .touch_motion
            .velocity_x
            .hypot(self.touch_motion.velocity_y);
        if speed < STOP_SPEED {
            self.touch_motion.velocity_x = 0.0;
            self.touch_motion.velocity_y = 0.0;
            self.touch_motion.last_inertia_ms = now_ms;
            return false;
        }
        let elapsed = now_ms.wrapping_sub(self.touch_motion.last_inertia_ms) as f32 / 1000.0;
        let dt = elapsed.min(MAX_STEP_SECONDS);
        self.touch_motion.last_inertia_ms = now_ms;
        if dt <= 0.0 {
            return false;
        }

        let before = self.view_position;
        self.scroll_by(ScreenVec::new(
            -self.touch_motion.velocity_x * dt,
            -self.touch_motion.velocity_y * dt,
        ));
        if (self.view_position.x - before.x).abs() < f32::EPSILON {
            self.touch_motion.velocity_x = 0.0;
        }
        if (self.view_position.y - before.y).abs() < f32::EPSILON {
            self.touch_motion.velocity_y = 0.0;
        }
        let decay = (-DECAY_PER_SECOND * dt).exp();
        self.touch_motion.velocity_x *= decay;
        self.touch_motion.velocity_y *= decay;
        self.view_position != before
    }

    pub fn screen_to_map(&self, screen_pt: ScreenPoint) -> Option<MapPoint> {
        let map_pt = self.screen_to_map_unchecked(screen_pt);
        if map_pt.x > 0.0
            && map_pt.y > 0.0
            && map_pt.x <= self.level_size.x
            && map_pt.y <= self.level_size.y
        {
            Some(map_pt)
        } else {
            None
        }
    }

    pub fn screen_to_map_unchecked(&self, screen_pt: ScreenPoint) -> MapPoint {
        screen_to_map(
            screen_pt,
            self.view_position,
            self.zoom_factor,
            self.camera_rotation(),
        )
    }

    pub fn map_to_screen(&self, map_pt: MapPoint) -> Option<ScreenPoint> {
        let screen_pt = self.map_to_screen_unclamped(map_pt);
        if screen_pt.x >= 0.0
            && screen_pt.y >= 0.0
            && screen_pt.x <= self.screen_size.x
            && screen_pt.y <= self.screen_size.y
        {
            Some(screen_pt)
        } else {
            None
        }
    }

    pub fn map_to_screen_unclamped(&self, map_pt: MapPoint) -> ScreenPoint {
        map_to_screen(
            map_pt,
            self.view_position,
            self.zoom_factor,
            self.camera_rotation(),
        )
    }

    fn clip_view(&mut self) {
        if self.view_position.x < 0.0 {
            self.view_position.x = 0.0;
        }
        if self.view_position.y < 0.0 {
            self.view_position.y = 0.0;
        }
        if self.level_size.x > 0.0 && self.level_size.y > 0.0 {
            // Clamp the rotated AABB, not the unrotated playfield: its centre
            // sits at view + playfield_centre / zoom. Cover both the target and
            // eased angles so no corner goes dark mid-transition.
            let (lower_target, upper_target) = rotated_view_bounds(
                self.screen_size,
                self.level_size,
                self.zoom_factor,
                self.camera_angle,
            );
            let (lower_display, upper_display) = rotated_view_bounds(
                self.screen_size,
                self.level_size,
                self.zoom_factor,
                self.display_angle,
            );
            let min_x = lower_target.x.max(lower_display.x).max(0.0);
            let min_y = lower_target.y.max(lower_display.y).max(0.0);
            let max_x = upper_target.x.min(upper_display.x).max(min_x);
            let max_y = upper_target.y.min(upper_display.y).max(min_y);
            self.view_position.x = self.view_position.x.max(min_x).min(max_x);
            self.view_position.y = self.view_position.y.max(min_y).min(max_y);
        }
    }
}

impl Default for ViewportState {
    fn default() -> Self {
        Self::new(1024.0, 768.0)
    }
}

#[cfg(test)]
mod viewport_touch_tests {
    use super::*;
    use crate::input_translator::{touch_target_padding, touch_target_rect};

    fn close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.001,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn ensure_on_screen_leaves_the_view_unchanged_when_the_target_is_visible() {
        let mut viewport = ViewportState::new(800.0, 600.0);
        viewport.set_level_size(2000.0, 2000.0);
        viewport.center_on_point(MapPoint::new(1000.0, 1000.0));
        let before = viewport.view_position;

        viewport.ensure_on_screen(MapPoint::new(1000.0, 1000.0));
        assert_eq!(viewport.view_position, before);
        viewport.ensure_on_screen(MapPoint::new(1100.0, 950.0));
        assert_eq!(viewport.view_position, before);
    }

    #[test]
    fn ensure_on_screen_pans_minimally_for_an_off_screen_target() {
        let mut viewport = ViewportState::new(800.0, 600.0);
        viewport.set_level_size(2000.0, 2000.0);
        viewport.center_on_point(MapPoint::new(1000.0, 1000.0));
        let before = viewport.view_position;

        viewport.ensure_on_screen(MapPoint::new(before.x - 10.0, before.y + 10.0));
        close(viewport.view_position.x, before.x - 10.0);
        close(viewport.view_position.y, before.y);
    }

    #[test]
    fn ensure_on_screen_can_be_disabled() {
        let mut viewport = ViewportState::new(800.0, 600.0);
        viewport.set_level_size(2000.0, 2000.0);
        viewport.center_on_point(MapPoint::new(1000.0, 1000.0));
        let before = viewport.view_position;
        viewport.set_ensure_selection_on_screen(false);

        viewport.ensure_on_screen(MapPoint::new(before.x - 100.0, before.y));
        assert_eq!(viewport.view_position, before);
    }

    #[test]
    fn rotated_view_corners_stay_inside_level() {
        let mut viewport = ViewportState::new(800.0, 680.0);
        viewport.set_level_size(1000.0, 1000.0);
        for steps in [-2, -1, 1, 2] {
            viewport.reset_rotation();
            viewport.rotate_by(steps);
            viewport.advance_rotation(0);
            viewport.advance_rotation(u32::MAX);
            let corners = screen_corners_to_map(
                viewport.view_position,
                viewport.screen_size,
                viewport.zoom_factor,
                viewport.camera_rotation(),
            );
            for corner in corners {
                assert!(
                    corner.x >= -0.01 && corner.x <= 1000.01,
                    "corner x {:.2} outside level at steps {steps}",
                    corner.x
                );
                assert!(
                    corner.y >= -0.01 && corner.y <= 1000.01,
                    "corner y {:.2} outside level at steps {steps}",
                    corner.y
                );
            }
        }
    }

    #[test]
    fn readout_expires() {
        assert!(!rotation_readout_visible(999, None));
        assert!(rotation_readout_visible(999, Some(1000)));
        assert!(!rotation_readout_visible(1000, Some(1000)));
        assert!(rotation_readout_visible(0, Some(u32::MAX)));
    }

    #[test]
    fn set_rotation_readout_sets_deadline() {
        let mut viewport = ViewportState::new(800.0, 680.0);
        viewport.set_rotation_readout(1000);
        assert_eq!(viewport.rotation_readout_until(), Some(2200));
        viewport.reset_rotation();
        assert_eq!(viewport.rotation_readout_until(), None);
    }

    #[test]
    fn small_level_rotation_refuses_steps_beyond_crisp_zoom() {
        let mut viewport = ViewportState::new(800.0, 680.0);
        viewport.set_level_size(200.0, 200.0);
        viewport.rotate_by(2);
        assert_eq!(viewport.camera_angle(), 0.0);
        assert!(
            viewport.zoom_factor <= 2.0,
            "zoom must stay crisp, got {}",
            viewport.zoom_factor
        );
        viewport.advance_rotation(0);
        viewport.advance_rotation(u32::MAX);
        viewport.zoom_by(0.5, None);
        assert!(
            viewport.zoom_factor <= 2.0,
            "zoom-out must stay crisp, got {}",
            viewport.zoom_factor
        );
    }

    #[test]
    fn rotation_cap_recomputed_after_resize() {
        let mut viewport = ViewportState::new(800.0, 680.0);
        viewport.set_level_size(1000.0, 1000.0);
        viewport.rotate_by(1);
        assert_eq!(viewport.camera_steps(), 1);
        viewport.set_screen_size(2400.0, 1800.0);
        viewport.rotate_by(1);
        assert_eq!(
            viewport.camera_steps(),
            1,
            "a wider screen must cap the step"
        );
        assert!(viewport.zoom_factor <= 2.0);
    }

    #[test]
    fn direction_step_restores_the_exact_camera_state() {
        let mut viewport = ViewportState::new(800.0, 600.0);
        viewport.set_level_size(2000.0, 2000.0);
        viewport.center_on_point(MapPoint::new(500.0, 400.0));
        viewport.rotate_by(1);
        viewport.rotate_heading(2);
        viewport.advance_rotation(0);
        viewport.zoom_by(0.25, None);

        let original = (
            viewport.view_position,
            viewport.old_view_position,
            viewport.zoom_factor,
            viewport.old_zoom_factor,
            viewport.player_zoom_factor,
            viewport.camera_angle(),
            viewport.compass_heading(),
            viewport.display_angle(),
        );
        assert_eq!(viewport.direction_step(), 0);

        viewport.step_direction(1);
        assert_eq!(viewport.direction_step(), 1);

        // While stepped away from zero the player may still move and rotate.
        viewport.center_on_point(MapPoint::new(900.0, 700.0));
        viewport.rotate_by(-1);
        viewport.rotate_heading(3);
        viewport.advance_rotation(150);
        viewport.zoom_by(0.5, None);

        viewport.step_direction(-1);
        assert_eq!(viewport.direction_step(), 0);
        assert_eq!(viewport.view_position, original.0);
        assert_eq!(viewport.old_view_position, original.1);
        close(viewport.zoom_factor, original.2);
        close(viewport.old_zoom_factor, original.3);
        close(viewport.player_zoom_factor, original.4);
        close(viewport.camera_angle(), original.5);
        close(viewport.compass_heading(), original.6);
        close(viewport.display_angle(), original.7);
    }

    #[test]
    fn direction_step_wraps_in_both_directions_and_restores_at_zero() {
        let mut viewport = ViewportState::new(800.0, 600.0);
        viewport.set_level_size(2000.0, 2000.0);
        viewport.center_on_point(MapPoint::new(500.0, 400.0));
        let original = (
            viewport.view_position,
            viewport.zoom_factor,
            viewport.camera_angle(),
            viewport.compass_heading(),
        );

        // Negative from zero wraps to the last step of the 24-step ring.
        viewport.step_direction(-1);
        assert_eq!(viewport.direction_step(), 23);
        viewport.center_on_point(MapPoint::new(800.0, 600.0));
        viewport.rotate_heading(1);
        // Positive from the last step lands exactly back on zero.
        viewport.step_direction(1);
        assert_eq!(viewport.direction_step(), 0);
        assert_eq!(viewport.view_position, original.0);
        close(viewport.zoom_factor, original.1);
        close(viewport.camera_angle(), original.2);
        close(viewport.compass_heading(), original.3);

        // The mirror path: positive from zero, negative back to zero.
        viewport.step_direction(1);
        assert_eq!(viewport.direction_step(), 1);
        viewport.zoom_by(0.25, None);
        viewport.step_direction(-1);
        assert_eq!(viewport.direction_step(), 0);
        close(viewport.zoom_factor, original.1);

        // A whole turn is a no-op: it neither changes the step nor discards
        // the camera captured for the next return to zero.
        viewport.step_direction(24);
        assert_eq!(viewport.direction_step(), 0);
        assert_eq!(viewport.view_position, original.0);
        viewport.step_direction(6);
        assert_eq!(viewport.direction_step(), 6);
        viewport.step_direction(-6);
        assert_eq!(viewport.direction_step(), 0);
        close(viewport.zoom_factor, original.1);
    }

    #[test]
    fn rotate_by_steps_and_director_restore() {
        use std::f32::consts::FRAC_PI_4;
        use std::f32::consts::FRAC_PI_8;
        let mut viewport = ViewportState::new(800.0, 680.0);
        viewport.set_level_size(1000.0, 1000.0);
        viewport.rotate_by(1);
        close(viewport.camera_angle(), FRAC_PI_8);
        assert_eq!(viewport.camera_steps(), 1);
        viewport.rotate_by(1);
        close(viewport.camera_angle(), FRAC_PI_4);
        viewport.rotate_by(1);
        close(viewport.camera_angle(), FRAC_PI_4);
        viewport.rotate_by(-3);
        close(viewport.camera_angle(), -FRAC_PI_8);
        viewport.reset_rotation();
        close(viewport.camera_angle(), 0.0);

        viewport.rotate_by(1);
        let idle = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(100.0, 100.0),
            zoom_factor: 1.0,
            slide_target: None,
            owns_view: false,
        };
        let owned = engine_api::DirectorCameraFrame {
            owns_view: true,
            ..idle
        };
        viewport.advance_director_camera(idle, owned, viewport.screen_size);
        close(viewport.camera_angle(), 0.0);
        viewport.advance_director_camera(owned, idle, viewport.screen_size);
        close(viewport.camera_angle(), FRAC_PI_8);
    }

    #[test]
    fn zoom_anchor_holds_at_rotated_angle() {
        let mut viewport = ViewportState::new(800.0, 680.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.rotate_by(1);
        let anchor = ScreenPoint::new(600.0, 200.0);
        let before = viewport.screen_to_map_unchecked(anchor);
        viewport.zoom_by(1.5, Some(anchor));
        let after = viewport.screen_to_map_unchecked(anchor);
        close(after.x, before.x);
        close(after.y, before.y);
    }

    #[test]
    fn combined_touch_transform_preserves_anchor() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(500.0, 400.0);
        let previous_centroid = ScreenPoint::new(300.0, 250.0);
        let anchor = viewport.screen_to_map_unchecked(previous_centroid);

        viewport.begin_touch_transform(true);
        viewport.apply_touch_transform(
            ScreenPoint::new(340.0, 270.0),
            ScreenVec::new(40.0, 20.0),
            1.5,
        );

        close(viewport.zoom_factor, 1.5);
        let transformed_anchor = viewport.screen_to_map_unchecked(ScreenPoint::new(340.0, 270.0));
        close(transformed_anchor.x, anchor.x);
        close(transformed_anchor.y, anchor.y);
    }

    #[test]
    fn director_pan_starts_at_local_view_and_finishes_at_script_target() {
        let mut viewport = ViewportState::new(1280.0, 720.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(2200.0, 1800.0);
        let view_size = ScreenSize::new(1024.0, 768.0);
        let idle = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(100.0, 200.0),
            zoom_factor: 1.0,
            slide_target: None,
            owns_view: false,
        };

        // LockUser and a timer before CameraGoto must leave the local view
        // where the player put it, even though the director is far away.
        let locked = engine_api::DirectorCameraFrame {
            owns_view: true,
            ..idle
        };
        viewport.advance_director_camera(idle, locked, view_size);
        assert_eq!(viewport.view_position, MapPoint::new(2200.0, 1800.0));
        let start = engine_api::DirectorCameraFrame {
            slide_target: Some(MapPoint::new(1100.0, 1200.0)),
            ..locked
        };
        viewport.advance_director_camera(locked, start, view_size);
        assert_eq!(viewport.view_position, MapPoint::new(2200.0, 1800.0));

        let halfway = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(600.0, 700.0),
            ..start
        };
        viewport.advance_director_camera(start, halfway, view_size);
        // The pan's origin is the host's own view, not the director cursor the
        // script left at the mission spawn. Halfway through the engine's pan,
        // the host is halfway from where the player was looking to the target.
        close(viewport.view_position.x, 1586.0);
        close(viewport.view_position.y, 1512.0);

        // Completion can clear the slide in the same tick that it arrives.
        let end = engine_api::DirectorCameraFrame {
            view_position: start.slide_target.unwrap(),
            slide_target: None,
            ..start
        };
        viewport.advance_director_camera(halfway, end, view_size);
        assert_eq!(viewport.view_position, MapPoint::new(972.0, 1224.0));
        viewport.advance_director_camera(end, end, view_size);
        assert_eq!(viewport.view_position, MapPoint::new(972.0, 1224.0));
    }

    #[test]
    fn cutscene_release_teleports_back_to_the_view_before_the_cutscene() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(2200.0, 1800.0);
        let view_size = viewport.screen_size;
        let spawn = MapPoint::new(100.0, 200.0);
        let room = MapPoint::new(1100.0, 1200.0);
        let idle = engine_api::DirectorCameraFrame {
            view_position: spawn,
            zoom_factor: 1.0,
            slide_target: None,
            owns_view: false,
        };
        let locked = engine_api::DirectorCameraFrame {
            owns_view: true,
            ..idle
        };
        viewport.advance_director_camera(idle, locked, view_size);

        let panning = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(600.0, 700.0),
            slide_target: Some(room),
            ..locked
        };
        viewport.advance_director_camera(locked, panning, view_size);
        let arrived = engine_api::DirectorCameraFrame {
            view_position: room,
            slide_target: None,
            ..locked
        };
        viewport.advance_director_camera(panning, arrived, view_size);
        assert_eq!(viewport.view_position, room);

        // The script unlocks without an explicit jump back: the camera must
        // return to where the player was before the cutscene, instantly.
        let released = engine_api::DirectorCameraFrame {
            owns_view: false,
            ..arrived
        };
        viewport.advance_director_camera(arrived, released, view_size);
        assert_eq!(viewport.view_position, MapPoint::new(2200.0, 1800.0));
    }

    #[test]
    fn cutscene_restore_brings_back_the_zoom_from_before_the_cutscene() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(2200.0, 1800.0);
        viewport.zoom_factor = 0.5;
        let view_size = viewport.screen_size;
        let idle = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(100.0, 200.0),
            zoom_factor: 0.5,
            slide_target: None,
            owns_view: false,
        };
        let locked = engine_api::DirectorCameraFrame {
            owns_view: true,
            ..idle
        };
        viewport.advance_director_camera(idle, locked, view_size);
        let zoomed = engine_api::DirectorCameraFrame {
            zoom_factor: 2.0,
            ..locked
        };
        viewport.advance_director_camera(locked, zoomed, view_size);
        let released = engine_api::DirectorCameraFrame {
            owns_view: false,
            ..zoomed
        };
        viewport.advance_director_camera(zoomed, released, view_size);
        close(viewport.zoom_factor, 0.5);
        assert_eq!(viewport.view_position, MapPoint::new(2200.0, 1800.0));
    }

    #[test]
    fn director_jump_interrupts_pan_and_adopts_destination() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(2200.0, 1800.0);
        let before = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(100.0, 200.0),
            zoom_factor: 1.0,
            slide_target: Some(MapPoint::new(1100.0, 1200.0)),
            owns_view: true,
        };
        let after = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(500.0, 600.0),
            slide_target: None,
            owns_view: false,
            ..before
        };
        viewport.advance_director_camera(before, after, viewport.screen_size);
        assert_eq!(viewport.view_position, after.view_position);
    }

    #[test]
    fn director_zoom_keeps_local_focal_point() {
        let mut viewport = ViewportState::new(1280.0, 720.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(2200.0, 1800.0);
        let center = ScreenPoint::new(640.0, 360.0);
        let focal_point = viewport.screen_to_map_unchecked(center);
        let before = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(100.0, 200.0),
            zoom_factor: 1.0,
            slide_target: None,
            owns_view: true,
        };
        let after = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(356.0, 392.0),
            zoom_factor: 2.0,
            ..before
        };
        viewport.advance_director_camera(before, after, ScreenSize::new(1024.0, 768.0));
        assert_eq!(viewport.zoom_factor, 2.0);
        assert_eq!(viewport.screen_to_map_unchecked(center), focal_point);
    }

    #[test]
    fn director_camera_is_identity_on_matching_canvas() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.adopt_director_camera(
            MapPoint::new(1234.5678, 987.6543),
            ScreenSize::new(1024.0, 768.0),
            0.5,
        );
        assert_eq!(viewport.view_position, MapPoint::new(1234.5678, 987.6543));
        assert_eq!(viewport.zoom_factor, 0.5);
    }

    #[test]
    fn director_camera_recentres_focal_point_on_widescreen_canvas() {
        // The engine framed focal point (1512, 1384) as top-left (1000, 1000)
        // in its 1024x768 virtual view. A 1280x720 host must show that same
        // point in the middle of its own canvas.
        let mut viewport = ViewportState::new(1280.0, 720.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.adopt_director_camera(
            MapPoint::new(1000.0, 1000.0),
            ScreenSize::new(1024.0, 768.0),
            1.0,
        );
        assert_eq!(viewport.view_position, MapPoint::new(872.0, 1024.0));
        let centre = viewport.screen_to_map_unchecked(ScreenPoint::new(640.0, 360.0));
        assert_eq!(centre, MapPoint::new(1512.0, 1384.0));

        // Zoomed out, the shift is measured in map pixels, so it doubles.
        viewport.adopt_director_camera(
            MapPoint::new(1000.0, 1000.0),
            ScreenSize::new(1024.0, 768.0),
            0.5,
        );
        assert_eq!(viewport.view_position, MapPoint::new(744.0, 1048.0));
    }

    #[test]
    fn zoom_step_walks_the_ladder_and_stops_at_the_ends() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);

        for expected in [1.25, 1.5, 1.75, 2.0] {
            viewport.zoom_step(ZoomDirection::In, None);
            close(viewport.zoom_factor, expected);
        }
        viewport.zoom_step(ZoomDirection::In, None);
        close(viewport.zoom_factor, 2.0);

        for expected in [1.75, 1.5, 1.25, 1.0, 0.875, 0.75, 0.625, 0.5] {
            viewport.zoom_step(ZoomDirection::Out, None);
            close(viewport.zoom_factor, expected);
        }
        viewport.zoom_step(ZoomDirection::Out, None);
        close(viewport.zoom_factor, 0.5);
    }

    #[test]
    fn zoom_step_from_an_off_ladder_value_moves_in_the_travel_direction() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.zoom_factor = 1.37;

        viewport.zoom_step(ZoomDirection::In, None);
        close(viewport.zoom_factor, 1.5);

        viewport.zoom_factor = 1.37;
        viewport.zoom_step(ZoomDirection::Out, None);
        close(viewport.zoom_factor, 1.25);
    }

    #[test]
    fn zoom_to_original_level_skips_the_ladder_stops() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);

        viewport.zoom_to_original_level(ZoomDirection::In);
        close(viewport.zoom_factor, 2.0);
        viewport.zoom_to_original_level(ZoomDirection::In);
        close(viewport.zoom_factor, 2.0);
        viewport.zoom_to_original_level(ZoomDirection::Out);
        close(viewport.zoom_factor, 1.0);
        viewport.zoom_to_original_level(ZoomDirection::Out);
        close(viewport.zoom_factor, 0.5);
        viewport.zoom_to_original_level(ZoomDirection::Out);
        close(viewport.zoom_factor, 0.5);

        viewport.zoom_factor = 1.37;
        viewport.zoom_to_original_level(ZoomDirection::Out);
        close(viewport.zoom_factor, 1.0);
        viewport.zoom_to_original_level(ZoomDirection::In);
        close(viewport.zoom_factor, 2.0);
    }

    #[test]
    fn zoom_to_original_level_keeps_the_screen_centre_fixed() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(1000.0, 900.0);
        let centre = ScreenPoint::new(512.0, 384.0);
        let anchor = viewport.screen_to_map_unchecked(centre);

        viewport.zoom_to_original_level(ZoomDirection::In);

        close(viewport.zoom_factor, 2.0);
        let moved = viewport.screen_to_map_unchecked(centre);
        close(moved.x, anchor.x);
        close(moved.y, anchor.y);
    }

    #[test]
    fn zoom_step_refuses_a_stop_the_map_cannot_fill() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        // 1024 / 0.875 = 1170 map pixels wide: the ladder's first step out
        // would show more map than the level has.
        viewport.set_level_size(1100.0, 900.0);

        viewport.zoom_step(ZoomDirection::Out, None);
        close(viewport.zoom_factor, 1.0);
        viewport.zoom_to_original_level(ZoomDirection::Out);
        close(viewport.zoom_factor, 1.0);
        assert!(!viewport.can_zoom_step(ZoomDirection::Out));
        assert!(viewport.can_zoom_step(ZoomDirection::In));
    }

    #[test]
    fn player_zoom_returns_when_the_director_releases_the_view() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.zoom_step(ZoomDirection::In, None);
        close(viewport.zoom_factor, 1.25);

        let view_size = ScreenSize::new(1024.0, 768.0);
        let idle = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(100.0, 200.0),
            zoom_factor: 1.0,
            slide_target: None,
            owns_view: false,
        };
        let scripted = engine_api::DirectorCameraFrame {
            zoom_factor: 2.0,
            owns_view: true,
            ..idle
        };
        viewport.advance_director_camera(idle, scripted, view_size);
        close(viewport.zoom_factor, 2.0);

        let released = engine_api::DirectorCameraFrame {
            owns_view: false,
            ..scripted
        };
        viewport.advance_director_camera(scripted, released, view_size);
        close(viewport.zoom_factor, 1.25);
    }

    #[test]
    fn pinch_counts_as_the_player_zoom_to_restore() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.begin_touch_transform(true);
        viewport.apply_touch_transform(
            ScreenPoint::new(400.0, 300.0),
            ScreenVec::new(0.0, 0.0),
            1.37,
        );
        close(viewport.zoom_factor, 1.37);

        let view_size = ScreenSize::new(1024.0, 768.0);
        let idle = engine_api::DirectorCameraFrame {
            view_position: MapPoint::new(100.0, 200.0),
            zoom_factor: 1.0,
            slide_target: None,
            owns_view: false,
        };
        let scripted = engine_api::DirectorCameraFrame {
            zoom_factor: 0.5,
            owns_view: true,
            ..idle
        };
        viewport.advance_director_camera(idle, scripted, view_size);
        close(viewport.zoom_factor, 0.5);

        let released = engine_api::DirectorCameraFrame {
            owns_view: false,
            ..scripted
        };
        viewport.advance_director_camera(scripted, released, view_size);
        close(viewport.zoom_factor, 1.37);
    }

    #[test]
    fn rejected_touch_transform_does_not_move_camera() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(500.0, 400.0);
        viewport.begin_touch_transform(false);
        viewport.apply_touch_transform(
            ScreenPoint::new(400.0, 300.0),
            ScreenVec::new(50.0, 20.0),
            1.2,
        );
        assert_eq!(viewport.view_position, MapPoint::new(500.0, 400.0));
        assert_eq!(viewport.zoom_factor, 1.0);
    }

    #[test]
    fn touch_zoom_and_inertia_hard_clamp_to_map() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(1200.0, 900.0);
        viewport.begin_touch_transform(true);
        viewport.apply_touch_transform(
            ScreenPoint::new(0.0, 0.0),
            ScreenVec::new(1000.0, 1000.0),
            0.01,
        );
        assert_eq!(viewport.zoom_factor, 0.5);
        assert_eq!(viewport.view_position, MapPoint::ZERO);

        viewport.end_touch_transform(ScreenVec::new(2000.0, 1200.0), false, 100);
        assert!(!viewport.advance_touch_inertia(116));
        assert_eq!(viewport.view_position, MapPoint::ZERO);
        assert!(!viewport.advance_touch_inertia(132));
    }

    #[test]
    fn cancelling_transform_disables_momentum() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(1000.0, 1000.0);
        viewport.begin_touch_transform(true);
        viewport.end_touch_transform(ScreenVec::new(1000.0, 0.0), true, 100);
        assert!(!viewport.advance_touch_inertia(150));
        assert_eq!(viewport.view_position, MapPoint::new(1000.0, 1000.0));
    }

    #[test]
    fn touch_inertia_clamps_implausible_release_velocity() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.view_position = MapPoint::new(1000.0, 1000.0);
        viewport.begin_touch_transform(true);
        viewport.end_touch_transform(ScreenVec::new(1_000_000.0, 0.0), false, 100);

        assert!(viewport.advance_touch_inertia(116));
        close(viewport.view_position.x, 920.0);
        close(viewport.view_position.y, 1000.0);
    }

    #[test]
    fn compass_heading_steps_wrap_at_full_turn() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        for _ in 0..24 {
            assert!(viewport.rotate_heading(1));
        }
        close(viewport.compass_heading(), 0.0);
        assert!(viewport.rotate_heading(1));
        close(viewport.compass_heading(), std::f32::consts::PI / 12.0);
        for _ in 0..24 {
            assert!(viewport.rotate_heading(-1));
        }
        close(viewport.compass_heading(), std::f32::consts::PI / 12.0);
    }

    #[test]
    fn compass_heading_composes_with_view_rotation() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        assert!(viewport.rotate_by(1));
        assert!(viewport.rotate_heading(1));
        close(
            viewport.effective_angle(),
            std::f32::consts::FRAC_PI_8 + std::f32::consts::PI / 12.0,
        );
        assert_eq!(viewport.camera_steps(), 2);
        close(viewport.camera_angle(), std::f32::consts::FRAC_PI_8);
    }

    /// #113 acceptance: a heading must produce a scene rendered for that
    /// direction, not the wrapped 16-row view-transform frame. Current code
    /// always returns one of those wrapped rows, so this fails on the shipped
    /// implementation.
    ///
    /// TODO(#113): enable once the host renderer can re-render from a scene
    /// direction. Blocked here: the map is one baked 2-D texture sampled by
    /// `map_quad.wgsl` with a rotation uniform, sprites have only the 16
    /// pre-rendered view rows, and there are no 3-D re-bake sources
    /// (docs/NEW_FEATURES.md). The renderers and shader that must consume a
    /// new direction path are outside this change's ownership.
    #[test]
    #[ignore = "#113: no scene re-render path; needs renderer/shader and source art outside this change"]
    fn compass_heading_does_not_reuse_the_wrapped_view_transform_row() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        viewport.rotate_heading(12);
        let row = viewport.camera_steps();
        assert!(
            !(-8_i8..=8).contains(&row),
            "at a half turn the renderer still selects wrapped view row {row}"
        );
    }

    #[test]
    fn compass_heading_is_not_refused_by_the_crispness_cap() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(64.0, 64.0);
        assert!(!viewport.rotate_by(1));
        assert!(viewport.rotate_heading(4));
        close(
            viewport.compass_heading(),
            4.0 * std::f32::consts::PI / 12.0,
        );
    }

    #[test]
    fn reset_rotation_clears_compass_heading() {
        let mut viewport = ViewportState::new(1024.0, 768.0);
        viewport.set_level_size(5000.0, 5000.0);
        assert!(viewport.rotate_heading(3));
        assert!(viewport.reset_rotation());
        close(viewport.compass_heading(), 0.0);
        close(viewport.effective_angle(), 0.0);
    }

    /// A click lands on whatever the renderer drew under the cursor. Zooming
    /// must not slide that map point away from the cursor, at any angle or
    /// ladder stop, or the next click selects/moves the wrong thing.
    #[test]
    fn zoom_steps_keep_the_click_target_under_the_cursor_at_both_angles() {
        for steps in [0_i8, 1] {
            let mut viewport = ViewportState::new(800.0, 680.0);
            viewport.set_level_size(5000.0, 5000.0);
            viewport.view_position = MapPoint::new(1000.0, 900.0);
            viewport.rotate_by(steps);
            viewport.advance_rotation(0);
            viewport.advance_rotation(u32::MAX);
            assert_eq!(viewport.display_angle(), viewport.camera_angle());

            let click = ScreenPoint::new(600.0, 200.0);
            for direction in [
                ZoomDirection::In,
                ZoomDirection::In,
                ZoomDirection::Out,
                ZoomDirection::Out,
            ] {
                let before = viewport
                    .screen_to_map(click)
                    .expect("click target is inside the level");
                viewport.zoom_step(direction, Some(click));
                let after = viewport
                    .screen_to_map(click)
                    .expect("click target is still inside the level");
                close(after.x, before.x);
                close(after.y, before.y);
            }
            close(viewport.zoom_factor, 1.0);
        }
    }

    /// A rotated playfield needs a larger zoom to stay inside the baked level.
    /// The stop below that floor must be refused by the same coverage rule
    /// that caps the rotation step, not accepted and then silently replaced by
    /// an off-ladder zoom (issue #99).
    #[test]
    fn rotated_zoom_out_refuses_a_stop_the_map_cannot_fill() {
        let mut viewport = ViewportState::new(800.0, 680.0);
        viewport.set_level_size(800.0, 600.0);
        assert!(viewport.rotate_by(2));
        viewport.advance_rotation(0);
        viewport.advance_rotation(u32::MAX);
        let crisp_floor = viewport.rotation_min_zoom();
        assert!(
            crisp_floor > 1.5 && crisp_floor < 1.75,
            "test needs a rotated map whose floor sits between two stops: {crisp_floor}"
        );

        assert!(
            !viewport.can_zoom_step(ZoomDirection::Out),
            "the 1.5 stop cannot fill a 45-degree view of this level"
        );
        viewport.zoom_step(ZoomDirection::Out, None);
        assert!(
            viewport.zoom_factor >= crisp_floor - 0.001,
            "zoom-out must not fall below the crisp rotation floor: {} < {crisp_floor}",
            viewport.zoom_factor
        );
    }

    /// Pinch zoom must respect the same crispness rule as the rotation cap:
    /// dropping below the rotated view's minimum zoom exposes un-baked pixels
    /// at the edges (issue #99).
    #[test]
    fn pinch_zoom_out_keeps_the_rotated_view_inside_the_level() {
        let mut viewport = ViewportState::new(800.0, 680.0);
        viewport.set_level_size(800.0, 600.0);
        assert!(viewport.rotate_by(2));
        viewport.advance_rotation(0);
        viewport.advance_rotation(u32::MAX);
        let crisp_floor = viewport.rotation_min_zoom();
        assert!(
            crisp_floor > 1.0,
            "test needs a rotated map that forces extra zoom: {crisp_floor}"
        );

        viewport.begin_touch_transform(true);
        viewport.apply_touch_transform(
            ScreenPoint::new(400.0, 300.0),
            ScreenVec::new(0.0, 0.0),
            0.5,
        );
        assert!(
            viewport.zoom_factor >= crisp_floor - 0.001,
            "pinch dropped zoom to {} below the crisp rotation floor {crisp_floor}",
            viewport.zoom_factor
        );
        for corner in screen_corners_to_map(
            viewport.view_position,
            viewport.screen_size,
            viewport.zoom_factor,
            viewport.camera_rotation(),
        ) {
            assert!(
                corner.x >= -0.01 && corner.x <= 800.01,
                "corner x {:.2} outside the baked level",
                corner.x
            );
            assert!(
                corner.y >= -0.01 && corner.y <= 600.01,
                "corner y {:.2} outside the baked level",
                corner.y
            );
        }
    }

    #[test]
    fn small_hud_fallback_targets_are_enlarged_to_finger_size() {
        // The old zoom fallback was 24x24 and the plan button 118x34 logical
        // pixels. Both gates must use the same helper, so one contract covers
        // the rectangle they test against.
        const MIN_FINGER_TARGET: f32 = 48.0;
        let zoom = touch_target_rect(100.0, 100.0, 24.0, 24.0);
        assert_eq!(zoom.2 - zoom.0, MIN_FINGER_TARGET);
        assert_eq!(zoom.3 - zoom.1, MIN_FINGER_TARGET);

        let plan = touch_target_rect(500.0, 700.0, 118.0, 34.0);
        assert_eq!(plan.2 - plan.0, 118.0, "wide targets keep their width");
        assert_eq!(plan.3 - plan.1, MIN_FINGER_TARGET);
    }

    #[test]
    fn touch_target_rect_keeps_the_widget_center() {
        let rect = touch_target_rect(200.0, 150.0, 24.0, 24.0);
        assert_eq!((rect.0 + rect.2) / 2.0, 200.0);
        assert_eq!((rect.1 + rect.3) / 2.0, 150.0);
        assert!(touch_target_padding() > 0.0);
    }

    #[test]
    fn touch_point_on_enlarged_edge_hits_the_target() {
        let rect = touch_target_rect(100.0, 100.0, 24.0, 24.0);
        // 11 px from the centre is outside the 24x24 sprite but inside the
        // finger-sized hit rect; boundary points must count as hits.
        let point = ScreenPoint::new(111.0, 100.0);
        assert!(point.x >= rect.0 && point.x <= rect.2);
        assert!(point.y >= rect.1 && point.y <= rect.3);
    }

    /// The world gate builds its dead zone from exactly these drawn rects.
    /// Every one of them must grow to the same 48×48 minimum through the
    /// shared helper, and a point beyond that padding stays a world point.
    #[test]
    fn every_hud_control_claims_its_finger_sized_padding() {
        use crate::corner_hud::CornerHudLayout;
        use crate::sherwood_hud::{SherwoodHudLayout, SherwoodRail};
        use crate::stature_hud::StatureHudLayout;
        use crate::touch_plan_hud::touch_target_hit;
        use crate::zoom_hud::ZoomHudLayout;

        let (w, h) = (800_u32, 600_u32);
        let zoom =
            ZoomHudLayout::for_screen_width(w, &crate::zoom_hud::ZoomButtonSprites::default());
        let corner = CornerHudLayout::for_resolution(
            w,
            h,
            &crate::corner_hud::CornerButtonSprites::default(),
        );
        let stature =
            StatureHudLayout::for_resolution(w, h, &crate::stature_hud::StatureSprites::default());
        let sherwood = SherwoodHudLayout::for_resolution(
            w,
            h,
            &crate::sherwood_hud::SherwoodButtonSprites::default(),
        );

        let rects = [
            ("zoom up", zoom.zoom_up),
            ("zoom down", zoom.zoom_down),
            ("clock", corner.clock),
            ("sight", corner.sight),
            ("quickstart", corner.quickstart),
            ("stature up", stature.up),
            ("stature down", stature.down),
        ]
        .into_iter()
        .chain(
            sherwood
                .occupied(SherwoodRail::PostCommit)
                .into_iter()
                .map(|rect| ("sherwood", rect)),
        );

        for (name, base) in rects {
            let centre_x = base.x() + base.width() as i32 / 2;
            let centre_y = base.y() + base.height() as i32 / 2;
            let bottom = base.y() + base.height() as i32;
            let padded = touch_target_rect(
                centre_x as f32,
                centre_y as f32,
                base.width() as f32,
                base.height() as f32,
            );
            assert!(
                padded.1 < base.y() as f32 || padded.3 > bottom as f32,
                "{name}: the drawn rect itself must grow"
            );
            assert!(
                touch_target_hit(base, centre_x, base.y() - 1),
                "{name}: one pixel of padding above the drawn rect is a hit"
            );
            assert!(
                touch_target_hit(base, centre_x, bottom),
                "{name}: one pixel of padding below the drawn rect is a hit"
            );
            assert!(
                touch_target_hit(base, padded.0 as i32, padded.1 as i32)
                    && touch_target_hit(base, padded.2 as i32, padded.3 as i32),
                "{name}: padded bounds are inclusive"
            );
            assert!(
                !touch_target_hit(base, centre_x, base.y() - 25)
                    && !touch_target_hit(base, centre_x, bottom + 25),
                "{name}: beyond the padded target is a miss"
            );
        }
    }

    #[test]
    fn presentation_world_camera_follows_the_focus() {
        let level = MapSize::new(1640.0, 1200.0);
        let screen = ScreenSize::new(960.0, 520.0);
        // Interior focus: a camera at the hall entrance is intentionally
        // clamped by the level bounds, so it cannot centre the focus there.
        let focus = MapPoint::new(800.0, 500.0);
        let mut viewport = ViewportState::for_presentation_world(screen, level, focus, 0.75);
        let center = viewport.map_to_screen(focus).expect("focus is visible");
        assert!((center.x - screen.x * 0.5).abs() < 1.0);
        let next = MapPoint::new(900.0, 600.0);
        viewport.center_on_point(next);
        let moved = viewport.map_to_screen(next).expect("new focus is visible");
        assert!((moved.x - screen.x * 0.5).abs() < 1.0);
        assert!(viewport.zoom_factor >= MIN_ZOOM && viewport.zoom_factor <= MAX_ZOOM);
    }

    /// A point no padded target owns stays a world point; the gate does not
    /// turn the whole screen into a HUD dead zone.
    #[test]
    fn padding_does_not_steal_unclaimed_world_clicks() {
        use crate::gfx_types::Rect as ScreenRect;
        use crate::touch_plan_hud::touch_target_claims;

        let hud = [
            ScreenRect::new(100, 100, 24, 24),
            ScreenRect::new(200, 300, 118, 34),
        ];
        assert!(touch_target_claims(hud, 100, 100));
        assert!(touch_target_claims(hud, 100, 88), "padded edge is claimed");
        assert!(!touch_target_claims(hud, 100, 75), "outside the padding");
        assert!(
            !touch_target_claims(hud, 500, 500),
            "an empty screen point belongs to the world"
        );
    }
}
