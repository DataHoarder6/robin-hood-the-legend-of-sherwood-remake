//! Per-frame mouse + corner-HUD input dispatch.
//!
//! Hosts `handle_mouse_input` (the big mouse-event walker that translates
//! polled events into engine commands), the corner-HUD button click
//! dispatchers, and `choose_recording_place` (the empty-slot picker for
//! the macro recorder).

use super::event_hud::InputModifiers;
use super::live_gameplay::LiveGameplayContext;
use super::sherwood_flow::{SherwoodCampaignFlow, SherwoodConfirmationAction};
use super::ui_task_state::{ActiveUiTask, OptionsSeed, OptionsTaskState, SaveLoadTaskState};
use super::{
    HandlerAction, MissionFrame, dispatch_local_command, dispatch_local_commands,
    required_menu_resources, try_dispatch_local_command,
};
use crate::app_effect::{AppEffect, SoundMode};
use crate::audio_backend::PlatformAudioBackend;
use crate::campaign_map::{self, CampaignMapChoice};
use crate::corner_hud::CornerButton;
use crate::cursor::CursorRenderer;
use crate::game::{Game, GameCallbacks};
use crate::gfx_types::GameEvent;
use crate::host::Host;
use crate::ingame_menu::widget_bridge::ModalScreenIo;
use crate::ingame_menu::widget_bridge::default_modal_cursor;
use crate::ingame_menu::{
    self, IngameMenuResources, PauseMenu, PauseMenuOutcome, SaveLoadMode, mission_description,
    resources,
};
use crate::input::ThreadedInput;
use crate::input_translator::InputTranslator;
use crate::main_entry::{RustCallbacks, SaveLoadRequest, current_mission_id};
use crate::menu::CampaignMapState;
use crate::renderer::Renderer;
use crate::sherwood_hud::{
    SherwoodButton, SherwoodButtonEnable, SherwoodHudClick, SherwoodHudLayout, SherwoodRail,
};
use crate::ui_panel::{self, PortraitCache, PortraitHitArea, PortraitTarget};
use crate::ui_screens::MissionChoice;
use crate::window::GameWindow;
use robin_assets::resource_manager::ResourceManager;
use robin_engine::coordinates as engine_coordinates;
use robin_engine::element as engine_element;
use robin_engine::element::{Command, Posture};
use robin_engine::engine as engine_api;
use robin_engine::engine::{BoxSelectionHits, Engine};
use robin_engine::game_operation::GameCode;
use robin_engine::mission as engine_mission;
use robin_engine::player_command as engine_player_command;
use robin_engine::player_command::{FrameCommands, PlayerCommand};
use robin_engine::profiles as engine_profiles;
use robin_engine::profiles::Action;
use robin_engine::sherwood_stat as engine_sherwood_stat;
use robin_engine::sound_cache::SampleLoader;
use robin_engine::tactical_control::{CombatStance, TacticalFormation};

/// Per-frame mouse-input dispatch.
///
/// Consumes the frame's polled `events`, walks each mouse event, and
/// either applies a `PlayerCommand` directly via `engine.apply_command`
/// or pushes it onto `frame_cmds` for replay recording.  The helper is
/// a straight transplant of the inline block from `run_mission`; no
/// outer-loop control flow (return / break) is involved — the only
/// `continue` statements inside are scoped to the `for event in events`
/// loop and transplant cleanly.
///
/// Button mapping (matching the original game):
///   Left click  = move / interact / select PC (context-sensitive)
///   Left drag   = green selection box
///   Left dblclk = run to location / interact
///   Right click = cancel / stop / deselect-box completion
///   Right drag  = red deselection box
pub(super) fn handle_mouse_input(
    mut ctx: MouseCtx<'_>,
    events: &[GameEvent],
    pause_menu: Option<&PauseMenu>,
    pause_closed_this_frame: bool,
) {
    let engine = ctx.engine;
    let host = &mut *ctx.host;
    // ── Portrait action countdown ──
    // Decrements once per frame. MakeFast fires on double-click within window.
    if host.frontend.input.gestures.portrait_action_countdown > 0 {
        host.frontend.input.gestures.portrait_action_countdown -= 1;
        if host.frontend.input.gestures.portrait_action_countdown == 0 {
            host.frontend.input.gestures.portrait_action_pc = None;
        }
    }

    // Reset `has_focus = true` once per draw frame so the next
    // frame's input dispatch starts un-suppressed.  A widget that
    // needs the mouse (minimap drag, future modal overlays) flips it
    // back to false; any mouse events processed after that point in
    // the same frame skip the engine-level dispatch (see the
    // `has_focus` guards on the LMB/RMB arms below).  Resetting at
    // the top of `handle_mouse_input` lets the very first mouse
    // event each frame land normally.
    host.frontend.input.controls.has_focus = true;

    for event in events {
        // Walk provenance in channel order: the press marker is set before the
        // paired MouseDown and cleared after the paired MouseUp, so the click
        // resolved by `on_left_mouse_up` still sees its touch origin.
        ctx.host.frontend.route_touch_click_source(event);
        if matches!(event, GameEvent::WindowFocusChanged(false)) {
            cancel_left_pointer(ctx.host, ctx.frame_cmds);
            ctx.host.frontend.lose_pointer_focus();
            continue;
        }
        if pause_menu.is_some() || pause_closed_this_frame {
            continue;
        }
        // When `user_locked` is set (by Command::LockUser, which
        // cutscenes and forced dialogues dispatch), MOUSE_MOVED
        // and MOUSE_BUTTON are dropped.  Filter all mouse events
        // here at the top of the dispatch loop.
        if engine.user_locked()
            && matches!(
                *event,
                GameEvent::MouseDown(..)
                    | GameEvent::MouseUp(..)
                    | GameEvent::MouseMove { .. }
                    | GameEvent::ViewportPan { .. }
                    | GameEvent::PointerCancel
                    | GameEvent::TouchDragCancelled { .. }
                    | GameEvent::TouchMotionStop
                    | GameEvent::TouchTransformStart { .. }
                    | GameEvent::TouchTransform { .. }
                    | GameEvent::TouchTransformEnd { .. }
            )
        {
            continue;
        }
        if ctx.host.frontend.local_player_count > 1 {
            let point = match *event {
                GameEvent::MouseDown(x, y, ..) | GameEvent::MouseUp(x, y, ..) => {
                    Some([x as f32, y as f32])
                }
                GameEvent::MouseMove { x, y, .. } => Some([x as f32, y as f32]),
                _ => None,
            };
            if let Some(point) = point
                && point[1] < ctx.screen_height as f32 - robin_engine::engine::PANNEL_HEIGHT
                && ctx
                    .host
                    .frontend
                    .split_screen
                    .views
                    .iter()
                    .find(|view| view.members.contains(&ctx.host.transport.local_seat().0))
                    .is_some_and(|view| !view.contains(point))
            {
                cancel_left_pointer(ctx.host, ctx.frame_cmds);
                continue;
            }
        }
        match *event {
            // ViewportPan is applied unconditionally in
            // `run_mission`'s always-on view-input pass so middle-
            // drag panning works during replay; nothing to do here.
            GameEvent::ViewportPan { .. } => {}
            GameEvent::TouchMotionStop => {}
            GameEvent::PointerCancel | GameEvent::TouchDragCancelled { button: 1 } => {
                cancel_left_pointer(ctx.host, ctx.frame_cmds);
            }
            GameEvent::TouchDragCancelled { button: 3 } => {
                ctx.host.frontend.cancel_right_pointer();
            }
            GameEvent::TouchDragCancelled { button } => {
                panic!("unsupported touch drag cancellation button {button}");
            }
            GameEvent::MouseDown(mx, my, 1, clicks) => {
                ctx.on_left_mouse_down(mx, my, clicks);
            }
            GameEvent::MouseDown(mx, my, 3, clicks) => {
                ctx.on_right_mouse_down(mx, my, clicks);
            }
            GameEvent::MouseMove { x, y, .. } => {
                ctx.on_mouse_move(x, y);
            }
            GameEvent::MouseUp(mx, my, 1) => {
                ctx.on_left_mouse_up(mx, my);
            }
            GameEvent::MouseUp(mx, my, 3) => {
                ctx.on_right_mouse_up(mx, my);
            }
            _ => {}
        }
    }
}

/// Mission borrows and per-frame facts shared by every mouse-event handler.
pub(super) struct MouseCtx<'a> {
    pub(super) engine: &'a Engine,
    pub(super) host: &'a mut Host,
    pub(super) assets: &'a engine_api::LevelAssets,
    pub(super) portrait_cache: &'a PortraitCache,
    pub(super) frame_cmds: &'a mut FrameCommands,
    pub(super) screen_width: u16,
    pub(super) screen_height: u16,
    /// Modifier keys sampled once for the whole event batch.
    pub(super) modifiers: InputModifiers,
}

/// Tear down a touch-originated left drag without running any release action.
/// In particular this must not box-select, perform a sword gesture, center the
/// minimap, or dispatch a world click when a second finger takes over.
fn cancel_left_pointer(host: &mut Host, frame_cmds: &mut FrameCommands) {
    if host.frontend.pointer_capture().minimap_drag_active()
        || host
            .frontend
            .presentation
            .engine_display
            .minimap()
            .drag_start()
    {
        dispatch_local_command(
            &host.transport,
            frame_cmds,
            &PlayerCommand::MinimapMouseUp { on_minimap: false },
        );
    }
    host.frontend.cancel_left_pointer();
}

// ─── Per-event handlers ─────────────────────────────────────────────

/// Whether a drawn box catches any unit the player can select.
fn box_selects_anything(hits: &BoxSelectionHits, control_tactical_units: bool) -> bool {
    hits.heroes > 0 || (control_tactical_units && hits.soldiers > 0)
}

impl MouseCtx<'_> {
    /// Left-mouse-down: begin drags (multi-selection box, swordfight
    /// gesture polyline, per-action drag) and route minimap presses.
    fn on_left_mouse_down(&mut self, mx: i32, my: i32, clicks: u8) {
        let (engine, assets) = (self.engine, self.assets);
        let planning_held = self.modifiers.plan;
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        let local_seat = host.transport.local_seat();
        {
            host.frontend.begin_left_pointer(
                engine_coordinates::ScreenPoint::new(mx as f32, my as f32),
                clicks,
            );

            // Portrait presses belong to the UI, even while the selected unit
            // is fighting. Keep the paired click, but never record it as a
            // world gesture or begin a selection/action drag beneath the panel.
            if ui_panel::hit_test_portrait_detailed(
                &engine.presentation_view(),
                local_seat,
                self.portrait_cache,
                self.screen_width,
                self.screen_height,
                mx as f32,
                my as f32,
            )
            .is_some()
            {
                host.frontend.input.disarm_left_drag();
                host.frontend.clear_gesture();
                return;
            }

            let click_pt = engine_coordinates::ScreenPoint::new(mx as f32, my as f32);
            let on_minimap = host
                .frontend
                .presentation
                .engine_display
                .minimap()
                .is_over_widget(click_pt);

            if on_minimap {
                let center = host
                    .frontend
                    .presentation
                    .engine_display
                    .resolve_minimap_center(click_pt, true, host.frontend.viewport.level_size);
                // Commands are queued until the simulation tick. Capture locally
                // so a move in this same event batch cannot hit the world.
                host.frontend.begin_minimap_drag(center.is_some());
                if let Some(point) = center {
                    host.frontend.viewport.center_on_point(point);
                    dispatch_local_command(
                        &host.transport,
                        frame_cmds,
                        &PlayerCommand::CenterCameraOnPoint { point },
                    );
                }
                // Minimap click — start drag if map is deployed.
                // In the event-driven model, MouseDown on the
                // minimap is inherently "entered nicely".
                let cmd = PlayerCommand::MinimapMouseDown {
                    click_pt,
                    continuing_drag: host
                        .frontend
                        .presentation
                        .engine_display
                        .minimap()
                        .drag_start(),
                };
                dispatch_local_command(&host.transport, frame_cmds, &cmd);
                // Don't start multi-selection when clicking minimap
            } else if !host.frontend.input.ignore_next_drag()
                && host.frontend.input.controls.has_focus
                && let Some(map_pt) = host.frontend.viewport.screen_to_map(click_pt)
            {
                // Left-drag dispatch:
                //   - `ignore_next_drag` → entire body skipped.
                //   - `has_focus == false` (UI widget grabbed
                //     focus earlier this frame) → skip engine-
                //     level mouse dispatch.
                //   - NoAction / HelpToClimb (with posture
                //     HelpingToClimb) → start multi-selection.
                //   - NoAction additionally bails on alt or
                //     locker.
                //   - Apple / Stone / Hit / HitHard / Heal /
                //     Lever / Strangle → fire the matching
                //     drag action (see `resolve_action_drag`).
                let selected_action = if planning_held {
                    engine.planned_action_for_seat(local_seat)
                } else {
                    engine.selected_action_for_seat(local_seat)
                };
                let is_swordfighting = crate::game_input::is_selected_unit_swordfighting(
                    &engine.presentation_view(),
                    local_seat,
                );
                match selected_action {
                    Action::HelpToClimb => {
                        let posture_ok = engine
                            .hero_selection(local_seat)
                            .first()
                            .and_then(|&id| engine.get_entity(id))
                            .map(|e| e.element_data().posture())
                            == Some(Posture::HelpingToClimb);
                        if posture_ok && !is_swordfighting {
                            host.frontend.input.start_multi_selection(map_pt);
                        }
                    }
                    Action::NoAction
                        if !engine.is_alt_effective(&host.frontend.input)
                            && !engine.view_locked()
                            && !is_swordfighting =>
                    {
                        host.frontend.input.start_multi_selection(map_pt);
                    }
                    Action::Apple
                    | Action::Stone
                    | Action::Hit
                    | Action::HitHard
                    | Action::Heal
                    | Action::Lever
                    | Action::Strangle
                        if !planning_held =>
                    {
                        let cmds =
                            crate::game_input::resolve_action_drag(host, engine, assets, map_pt);
                        dispatch_local_commands(&host.transport, frame_cmds, &cmds);
                    }
                    _ => {
                        // Other actions (Bow, Net, Purse,
                        // WaspNest, Shield/BigShield, Ale,
                        // Beggar, Listen, Whistle, Eat, Guzzle)
                        // have no drag arm — drag is a no-op
                        // while they're armed.
                    }
                }
            }
        }
    }
}

impl MouseCtx<'_> {
    /// Right-mouse-down: start the deselection drag.  Only `NoAction`
    /// enables it, and only when not in swordfight, not Alt-held, and not
    /// Locker-latched — missing any of these guards caused right-drag to
    /// deselect PCs during swordfight, while an action was armed, etc.
    fn on_right_mouse_down(&mut self, _mx: i32, _my: i32, clicks: u8) {
        let engine = self.engine;
        let planning_held = self.modifiers.plan;
        let host = &mut *self.host;
        let local_seat = host.transport.local_seat();
        {
            host.frontend.begin_right_pointer(clicks);

            // `has_focus` gate: a UI widget that grabbed
            // focus this frame blocks the deselection-drag
            // from starting.
            let cancelling_planned_action =
                planning_held && engine.planned_action_for_seat(local_seat) != Action::NoAction;
            let guard_ok = !cancelling_planned_action
                && !crate::game_input::is_selected_unit_swordfighting(
                    &engine.presentation_view(),
                    local_seat,
                )
                && engine.selected_action_for_seat(local_seat) == engine_profiles::Action::NoAction
                && !engine.is_alt_effective(&host.frontend.input)
                && !engine.view_locked()
                && host.frontend.input.controls.has_focus;
            if guard_ok
                && let Some(map_pt) = host
                    .frontend
                    .viewport
                    .screen_to_map(engine_coordinates::ScreenPoint::new(_mx as f32, _my as f32))
            {
                host.frontend.input.start_multi_unselection(map_pt);
            }
        }
    }
}

impl MouseCtx<'_> {
    /// Mouse-move: swordfight gesture polyline, minimap hover/drag,
    /// selection-box updates, and the per-frame action-drag dispatch.
    fn on_mouse_move(&mut self, x: i32, y: i32) {
        let (engine, assets) = (self.engine, self.assets);
        let planning_held = self.modifiers.plan;
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        let local_seat = host.transport.local_seat();
        {
            let mouse_pt = engine_coordinates::ScreenPoint::new(x as f32, y as f32);

            // While a left drag is in progress and the player
            // has a swordfighting PC selected (and isn't
            // holding alt or in another action mode), append
            // every mouse move to the swordfight gesture
            // polyline.  Gated on `is_dragging` (not
            // `left_mouse_down`) so a portrait re-arm on a
            // double-click stops the append path.
            if host.frontend.input.is_dragging()
                && !host.frontend.pointer_capture().minimap_drag_active()
                && !engine.is_alt_effective(&host.frontend.input)
                && engine.selected_action_for_seat(local_seat) == Action::NoAction
                && crate::game_input::is_selected_unit_swordfighting(
                    &engine.presentation_view(),
                    local_seat,
                )
            {
                host.frontend.add_gesture_point(mouse_pt);
            }

            // ── Minimap hover / drag update ──
            // Single command handles ui_state, entered_nicely,
            // capture, and drag continuation.
            let cmd = PlayerCommand::MinimapMouseMove {
                mouse_pt,
                left_mouse_down: host.frontend.input.left_mouse_down(),
                continuing_drag: host.frontend.input.left_mouse_down()
                    && host
                        .frontend
                        .presentation
                        .engine_display
                        .minimap()
                        .drag_start(),
            };
            dispatch_local_command(&host.transport, frame_cmds, &cmd);

            if host.frontend.input.left_mouse_down()
                && host.frontend.pointer_capture().minimap_camera_drag_active()
                && let Some(point) = host
                    .frontend
                    .presentation
                    .engine_display
                    .resolve_minimap_center(mouse_pt, true, host.frontend.viewport.level_size)
            {
                host.frontend.viewport.center_on_point(point);
            }

            // Multi-selection box drag (only when not minimap-dragging).
            // Skip the entire drag body while
            // `ignore_next_drag` is latched — the drag never
            // started (guarded at MouseDown), so nothing to
            // update either way; keep the guard for safety.
            if host.frontend.input.left_mouse_down()
                && !host.frontend.pointer_capture().minimap_drag_active()
                && !host
                    .frontend
                    .presentation
                    .engine_display
                    .minimap()
                    .drag_start()
                && host.frontend.input.multi_selection_active()
                && !host.frontend.input.ignore_next_drag()
                && let Some(map_pt) = host.frontend.viewport.screen_to_map(mouse_pt)
            {
                host.frontend.input.update_multi_selection(map_pt);
            }
            if host.frontend.input.controls.right_mouse_down
                && host.frontend.input.multi_unselection_active()
                && let Some(map_pt) = host.frontend.viewport.screen_to_map(mouse_pt)
            {
                host.frontend.input.update_multi_selection(map_pt);
            }

            // ── Action-drag dispatch ──
            // Fire the armed action on every mouse-move frame
            // while the left button is held: when an action
            // like Hit / Apple / Strangle is armed, the moment
            // the cursor crosses over a focusable target the
            // command launches immediately (not at MouseUp).
            //
            // Skip when dragging over the minimap — the
            // minimap captures the drag — and when
            // `ignore_next_drag` has suppressed this drag
            // cycle.
            if !planning_held
                && host.frontend.input.is_dragging()
                && !host.frontend.pointer_capture().minimap_drag_active()
                && !host
                    .frontend
                    .presentation
                    .engine_display
                    .minimap()
                    .drag_start()
                && !host.frontend.input.ignore_next_drag()
                && let Some(map_pt) = host.frontend.viewport.screen_to_map(mouse_pt)
            {
                let selected_action = engine.selected_action_for_seat(local_seat);
                if matches!(
                    selected_action,
                    robin_engine::profiles::Action::Apple
                        | robin_engine::profiles::Action::Stone
                        | robin_engine::profiles::Action::Hit
                        | robin_engine::profiles::Action::HitHard
                        | robin_engine::profiles::Action::Heal
                        | robin_engine::profiles::Action::Lever
                        | robin_engine::profiles::Action::Strangle
                ) {
                    let cmds = crate::game_input::resolve_action_drag(host, engine, assets, map_pt);
                    dispatch_local_commands(&host.transport, frame_cmds, &cmds);
                }
            }
        }
    }
}

impl MouseCtx<'_> {
    /// Left-mouse-up: minimap release, box-select completion, portrait
    /// clicks, or the world left-click resolver.
    fn on_left_mouse_up(&mut self, mx: i32, my: i32) {
        let engine = self.engine;
        let assets = self.assets;
        let portrait_cache = self.portrait_cache;
        let (screen_width, screen_height) = (self.screen_width, self.screen_height);
        let shift_held = self.modifiers.shift;
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        let local_seat = host.transport.local_seat();
        {
            let is_double = host.frontend.release_left_pointer();

            // ── Minimap click / drag-end handling ──
            // Checks dragged flag, dead zone, and dispatches
            // to open or center-on-click.  Also handles drag
            // release outside the minimap (cleans up drag
            // state so it doesn't linger).
            let click_pt = engine_coordinates::ScreenPoint::new(mx as f32, my as f32);
            let on_minimap = host
                .frontend
                .presentation
                .engine_display
                .minimap()
                .is_over_widget(click_pt);
            let minimap_handled = on_minimap
                || host.frontend.pointer_capture().minimap_drag_active()
                || host
                    .frontend
                    .presentation
                    .engine_display
                    .minimap()
                    .drag_start();
            host.frontend.end_minimap_drag();
            if minimap_handled {
                let center_on = host
                    .frontend
                    .presentation
                    .engine_display
                    .resolve_minimap_center(
                        click_pt,
                        on_minimap,
                        host.frontend.viewport.level_size,
                    );
                let cmd = PlayerCommand::MinimapMouseUp { on_minimap };
                dispatch_local_command(&host.transport, frame_cmds, &cmd);
                if let Some(point) = center_on {
                    host.frontend.viewport.center_on_point(point);
                    dispatch_local_command(
                        &host.transport,
                        frame_cmds,
                        &PlayerCommand::CenterCameraOnPoint { point },
                    );
                }
                host.frontend.input.cancel_multi_selection();
            }

            if minimap_handled {
                // Consumed by minimap — skip normal picking
            } else if !host.frontend.input.controls.has_focus {
                // When a UI widget grabbed focus earlier this
                // frame, the engine-level left-click is
                // silently dropped. The active multi-selection
                // drag (if any) is still cleaned up below so
                // the next frame starts clean.
            } else if host.frontend.input.multi_selection_active()
                && host.frontend.input.draw_multi_selection()
            {
                // Drag was large enough — box-select all PCs in the area.
                // Shift adds to existing selection. An empty box is not a
                // deselect gesture: it dispatches nothing.
                let pt1 = host.frontend.input.multi_selection_pt1();
                let pt2 = host.frontend.input.multi_selection_pt2();
                let hits = engine.box_selection_hits(local_seat.0 as usize, assets, pt1, pt2);
                if box_selects_anything(&hits, host.frontend.preferences().control_tactical_units())
                {
                    let cmd = PlayerCommand::BoxSelect {
                        pt1,
                        pt2,
                        shift: shift_held,
                    };
                    dispatch_local_command(&host.transport, frame_cmds, &cmd);
                    if host.frontend.preferences().control_tactical_units() {
                        let tactical_cmd = PlayerCommand::BoxSelectTacticalUnits {
                            pt1,
                            pt2,
                            shift: shift_held,
                        };
                        dispatch_local_command(&host.transport, frame_cmds, &tactical_cmd);
                    }
                    tracing::info!(
                        "Box-select: {} PCs and {} allied soldiers selected",
                        engine.hero_selection(local_seat).len(),
                        engine.tactical_selection(local_seat).len(),
                    );
                } else {
                    tracing::debug!("empty box selection ignored");
                }
            } else {
                // Single click (drag too small or no drag started — e.g. panel clicks
                // where screen_to_map returns None so multi_selection never started).
                host.frontend.input.cancel_multi_selection();

                // If a swordfight gesture drag was being recorded, the LMB-up
                // commits that gesture — skip portrait hit-testing so a release
                // over a portrait doesn't accidentally select that PC.
                let swordfight_drag = crate::game_input::is_selected_unit_swordfighting(
                    &engine.presentation_view(),
                    local_seat,
                ) && !host.frontend.mouse_way().is_empty();

                // Check portrait panel first (detailed sub-area hit-test).
                let portrait_hit = if swordfight_drag {
                    None
                } else {
                    ui_panel::hit_test_portrait_detailed(
                        &engine.presentation_view(),
                        local_seat,
                        portrait_cache,
                        screen_width,
                        screen_height,
                        mx as f32,
                        my as f32,
                    )
                };

                if let Some(hit) = portrait_hit {
                    if self.on_portrait_click(&hit, is_double) {
                        // `true` mirrors the original `continue`:
                        // the click was fully consumed, skip the
                        // trailing multi-selection cleanup.
                        return;
                    }
                } else {
                    self.on_world_click(mx, my, is_double);
                }
            }

            // Clean up multi-selection state at the end of the
            // left-click handler.
            self.host.frontend.input.cancel_selection_gestures();
        }
    }
}

impl MouseCtx<'_> {
    /// Left-mouse-up on a portrait: quick-action slots, macro commit,
    /// Shield/Heal portrait targeting, burned-portrait widgets, and
    /// portrait (re)selection.
    ///
    /// Returns `true` when the click was fully consumed and the caller
    /// must skip its trailing multi-selection cleanup (the paths that were
    /// `continue` statements before extraction).
    fn on_portrait_click(&mut self, hit: &ui_panel::PortraitHit, is_double: bool) -> bool {
        let engine = self.engine;
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;

        if matches!(
            hit.area,
            PortraitHitArea::PageLeft | PortraitHitArea::PageRight
        ) {
            let delta = if hit.area == PortraitHitArea::PageLeft {
                -1
            } else {
                1
            };
            let cmd = PlayerCommand::PageTacticalPortraits { delta };
            dispatch_local_command(&host.transport, frame_cmds, &cmd);
            return true;
        }

        if !matches!(hit.target, PortraitTarget::Pc(_)) {
            self.on_allied_portrait_click(hit);
            return true;
        }
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        {
            let pc_id = hit.pc_id;

            if let PortraitHitArea::QuickAction(slot) = hit.area {
                let has_macro = engine.has_quick_action(pc_id, slot);
                let is_recording_slot = engine.is_qa_recording_for(pc_id);
                if engine.is_recording_macro() && is_recording_slot {
                    let cmd = PlayerCommand::ChangeQaMemory { slot };
                    dispatch_local_command(&host.transport, frame_cmds, &cmd);
                } else if has_macro {
                    let cmd = PlayerCommand::StartMacro {
                        pc: Some(pc_id),
                        slot,
                    };
                    dispatch_local_command(&host.transport, frame_cmds, &cmd);
                } else {
                    return true;
                }
                host.frontend.input.cancel_selection_gestures();
                return true;
            }

            // ── Portrait click while recording: stop & commit ──
            // Clicking the portrait of the PC currently
            // being recorded dispatches a
            // stop-recording-macro and swallows the
            // click.  Scoped to visage/scroll areas
            // (non-action-button, non-burned) so the
            // portrait body acts as the "commit macro"
            // button during recording.
            let macro_stop_handled = !hit.is_burned
                && !is_double
                && engine.is_qa_recording_for(pc_id)
                && matches!(
                    hit.area,
                    PortraitHitArea::TopScroll
                        | PortraitHitArea::BottomScroll
                        | PortraitHitArea::Visage
                );
            if macro_stop_handled {
                let cmd = PlayerCommand::StopRecordingMacro;
                dispatch_local_command(&host.transport, frame_cmds, &cmd);
                tracing::info!("Portrait click: stop recording macro on slot {}", hit.slot);
                // Swallow the click.
                host.frontend.input.cancel_selection_gestures();
                return true;
            }

            // ── Shield/Heal portrait targeting ──
            // When a Shield/BigShield/Heal action is
            // pending, clicking a non-burned portrait
            // commits that action on the portrait's PC.
            let mut portrait_action_handled = macro_stop_handled;
            if !hit.is_burned && !is_double && !macro_stop_handled {
                portrait_action_handled = self.on_portrait_action_target(hit);
            }

            if portrait_action_handled {
                // Click consumed by portrait action targeting
            } else if hit.is_burned {
                self.on_burned_portrait_click(hit);
            } else if is_double {
                self.on_double_portrait_click(hit);
            } else {
                self.on_normal_portrait_click(hit);
            }
        }
        false
    }

    /// Allied (tactical) portrait click: page, pin, stance/formation/patrol
    /// buttons and group reselection. The caller treats it as fully consumed.
    fn on_allied_portrait_click(&mut self, hit: &ui_panel::PortraitHit) {
        let engine = self.engine;
        let (shift_held, ctrl_held) = (self.modifiers.shift, self.modifiers.ctrl);
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        let local_seat = host.transport.local_seat();
        {
            let members = match hit.target {
                PortraitTarget::AlliedSelection => engine.tactical_selection(local_seat),
                PortraitTarget::AlliedGroup(group_id) => engine
                    .tactical_pinned_groups(local_seat)
                    .iter()
                    .find(|group| group.id == group_id)
                    .unwrap_or_else(|| {
                        panic!("portrait references missing allied group {group_id}")
                    })
                    .members
                    .as_slice(),
                PortraitTarget::Pc(_) => unreachable!(),
            };
            match hit.area {
                PortraitHitArea::Pin => {
                    let cmd = match hit.target {
                        PortraitTarget::AlliedSelection => PlayerCommand::PinTacticalSelection,
                        PortraitTarget::AlliedGroup(group_id) => {
                            PlayerCommand::UnpinTacticalGroup { group_id }
                        }
                        PortraitTarget::Pc(_) => unreachable!(),
                    };
                    dispatch_local_command(&host.transport, frame_cmds, &cmd);
                }
                PortraitHitArea::AlliedAction(0) => {
                    let stance = members
                        .first()
                        .and_then(|id| engine.tactical_order(*id))
                        .map_or(CombatStance::Defensive, |order| order.stance)
                        .next();
                    let cmd = PlayerCommand::SetCombatStance {
                        soldiers: members.to_vec(),
                        stance,
                    };
                    dispatch_local_command(&host.transport, frame_cmds, &cmd);
                }
                PortraitHitArea::AlliedAction(1) => {
                    let formation = members
                        .first()
                        .and_then(|id| engine.tactical_order(*id))
                        .map_or(TacticalFormation::Line, |order| order.formation);
                    host.frontend
                        .arm_tactical_patrol(members.to_vec(), formation);
                }
                PortraitHitArea::AlliedAction(2) => {
                    let formation = members
                        .first()
                        .and_then(|id| engine.tactical_order(*id))
                        .map_or(TacticalFormation::Line, |order| order.formation)
                        .next();
                    let cmd = PlayerCommand::SetTacticalFormation {
                        soldiers: members.to_vec(),
                        formation,
                    };
                    dispatch_local_command(&host.transport, frame_cmds, &cmd);
                }
                PortraitHitArea::TopScroll
                | PortraitHitArea::BottomScroll
                | PortraitHitArea::Visage => {
                    center_on_reselected_allied_portrait(
                        host,
                        engine,
                        local_seat,
                        members,
                        shift_held || ctrl_held,
                        hit.area,
                    );
                    if let PortraitTarget::AlliedGroup(group_id) = hit.target {
                        let cmd = PlayerCommand::SelectTacticalGroup {
                            group_id,
                            append: shift_held || ctrl_held,
                        };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                    }
                }
                _ => {}
            }
        }
    }

    /// Shield/Heal portrait targeting on a non-burned, single-clicked PC
    /// portrait. Returns whether the pending action consumed the click.
    fn on_portrait_action_target(&mut self, hit: &ui_panel::PortraitHit) -> bool {
        let engine = self.engine;
        let planning_held = self.modifiers.plan;
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        let local_seat = host.transport.local_seat();
        let pc_id = hit.pc_id;
        {
            {
                let selected_action = if planning_held {
                    engine.planned_action_for_seat(local_seat)
                } else {
                    engine.selected_action_for_seat(local_seat)
                };
                match selected_action {
                    Action::Heal => {
                        if crate::game_input::is_valid_heal_portrait_target(engine, pc_id) {
                            if let Some(&healer_id) = engine.hero_selection(local_seat).first() {
                                let cmds = vec![
                                    PlayerCommand::LaunchInteraction {
                                        actor: healer_id,
                                        target: pc_id,
                                        command: Command::HealCmd,
                                        running: false,
                                    },
                                    PlayerCommand::CancelAction { pc_id: healer_id },
                                ];
                                let cmds = crate::game_input::queue_shift_click_commands(
                                    cmds,
                                    selected_action,
                                    planning_held,
                                );
                                dispatch_local_commands(&host.transport, frame_cmds, &cmds);
                                tracing::info!("Portrait heal: {:?} → heal {:?}", healer_id, pc_id);
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    }
                    Action::Shield | Action::BigShield => {
                        if let Some(&shielder_id) = engine.hero_selection(local_seat).first()
                            && let Some(cmds) = crate::game_input::resolve_shield_portrait_click(
                                engine,
                                local_seat,
                                shielder_id,
                                pc_id,
                                planning_held,
                            )
                        {
                            if !cmds.is_empty() {
                                dispatch_local_commands(&host.transport, frame_cmds, &cmds);
                                tracing::info!(
                                    "Portrait shield protectee: {:?} → {:?}",
                                    shielder_id,
                                    pc_id
                                );
                            }
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            }
        }
    }

    /// Click on a burned (coma / replaced) PC portrait: amulet, guard and
    /// trumpet widgets.
    fn on_burned_portrait_click(&mut self, hit: &ui_panel::PortraitHit) {
        let engine = self.engine;
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        let pc_id = hit.pc_id;
        {
            {
                // ── Burned portrait clicks ──
                match hit.area {
                    PortraitHitArea::Amulet => {
                        // Amulet click revives from coma.
                        tracing::info!(
                            "Portrait amulet click: slot {}, reviving from coma",
                            hit.slot
                        );
                        let cmd = PlayerCommand::ResetComa { pc_id };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                    }
                    PortraitHitArea::Guard => {
                        // Guard click centers on the guard.
                        if let Some(guard_pos) = engine.get_guard_position(pc_id) {
                            tracing::info!("Portrait guard click: centering on guard");
                            host.frontend.viewport.center_on_point(guard_pos);
                        }
                    }
                    PortraitHitArea::Trumpet => {
                        // Burned-branch trumpet click
                        // dispatches `SendReinforcement`,
                        // which clears `trumpet_enabled`
                        // (so the player can't queue a
                        // second replacement while the
                        // first is in flight), posts the
                        // PC message, arms
                        // `time_till_reinforcement`, and
                        // plays the new-peasant jingle.
                        tracing::info!(
                            "Portrait trumpet click: slot {}, requesting reinforcement",
                            hit.slot
                        );
                        let cmd = PlayerCommand::SendReinforcement { pc_id };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                    }
                    _ => {
                        // Other burned areas: no action
                        // (double-click is a no-op in
                        // burned state).
                    }
                }
            }
        }
    }

    /// Double-click on a non-burned PC portrait: MakeFast, select, or center.
    fn on_double_portrait_click(&mut self, hit: &ui_panel::PortraitHit) {
        let (engine, assets) = (self.engine, self.assets);
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        let pc_id = hit.pc_id;
        {
            {
                // ── Double-click on non-burned portrait ──
                // If the action countdown is active, a
                // double-click accelerates the
                // last-dispatched action (MakeFast).
                if host.frontend.input.gestures.portrait_action_countdown > 0 {
                    if let Some(fast_pc) = host.frontend.input.gestures.portrait_action_pc {
                        let cmd = PlayerCommand::MakePcFast { pc_id: fast_pc };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                    }
                    host.frontend.input.gestures.portrait_action_countdown = 0;
                    host.frontend.input.gestures.portrait_action_pc = None;
                } else if engine.is_pc_selectable(assets, pc_id) {
                    let cmd = PlayerCommand::SelectPc {
                        pc_id,
                        append: false,
                    };
                    dispatch_local_command(&host.transport, frame_cmds, &cmd);
                    tracing::info!("Portrait double-click: selected slot {}", hit.slot);
                } else if let Some(ent) = engine.get_entity(pc_id) {
                    host.frontend
                        .viewport
                        .center_on_point(ent.position_iface().map_position());
                    tracing::info!("Portrait double-click: centering on non-selectable PC");
                }
            }
        }
    }

    /// Single click on a non-burned PC portrait: action buttons, reselection
    /// and plain selection.
    fn on_normal_portrait_click(&mut self, hit: &ui_panel::PortraitHit) {
        let (engine, assets) = (self.engine, self.assets);
        let (planning_held, ctrl_held) = (self.modifiers.plan, self.modifiers.ctrl);
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;

        // Touch-only quick-group latch. This is the sole consumer of the mode:
        // keyboard modifiers and unlatched taps keep their existing selection
        // path, and a latched *touch* tap dispatches exactly one command. The
        // host-only source marker keeps an armed latch from capturing a
        // physical left click, which has no such marker.
        let quick_group = if host.frontend.touch_primary_click() {
            match host.frontend.touch_quick_group_mode() {
                crate::input_translator::TouchQuickGroupMode::Off => None,
                crate::input_translator::TouchQuickGroupMode::Assign => Some(true),
                crate::input_translator::TouchQuickGroupMode::Recall => Some(false),
            }
        } else {
            None
        };
        if let Some(assign) = quick_group {
            let cmd = if assign {
                PlayerCommand::AssignQuickGroup { index: hit.slot }
            } else {
                PlayerCommand::RecallQuickGroup { index: hit.slot }
            };
            dispatch_local_command(&host.transport, frame_cmds, &cmd);
            return;
        }

        let local_seat = host.transport.local_seat();
        let pc_id = hit.pc_id;
        {
            {
                // ── Normal click on non-burned portrait ──
                match hit.area {
                    PortraitHitArea::ActionButton(btn_idx) => {
                        // A left click always selects the action. Ammo dropping is
                        // exclusively a right-click gesture in the original UI.
                        let Some(profile_action) = engine
                            .get_entity(pc_id)
                            .and_then(|entity| entity.pc_data())
                            .and_then(|pc| {
                                assets
                                    .profile_manager
                                    .get_character(pc.profile_index)
                                    .and_then(|profile| profile.actions.get(btn_idx as usize))
                            })
                            .copied()
                        else {
                            tracing::warn!(
                                "Portrait left-click ignored: missing action {} for {:?}",
                                btn_idx,
                                pc_id
                            );
                            return;
                        };
                        let dispatched = portrait_action_dispatchable(
                            planning_held,
                            profile_action,
                            engine.can_dispatch_pc_action(assets, pc_id, btn_idx),
                        );
                        if dispatched {
                            let planned_action = profile_action;
                            let cmd = if planning_held {
                                PlayerCommand::SelectPlannedAction {
                                    pc_id,
                                    action: planned_action,
                                }
                            } else {
                                PlayerCommand::SelectAction {
                                    pc_id,
                                    action_index: btn_idx as u32,
                                }
                            };
                            dispatch_local_command(&host.transport, frame_cmds, &cmd);
                            host.frontend.input.gestures.portrait_action_countdown = 5;
                            host.frontend.input.gestures.portrait_action_pc =
                                engine.hero_selection(local_seat).first().copied();

                            // Action-button click only arms
                            // the action; the fire-on-target step
                            // happens on the second click of the
                            // two-click flow.  The armed-then-fire
                            // branch lives in the
                            // `portrait_action_handled` path
                            // above, which pulls the actor from
                            // the seat selection, uses the
                            // clicked portrait's PC as the
                            // target, and emits a trailing
                            // `CancelAction`.
                            //
                            // Shield/BigShield additionally have a
                            // two-click danger-point + protected
                            // state machine that a same-click
                            // shortcut cannot cover; sticking to
                            // the two-click flow keeps the path
                            // consistent.

                            tracing::info!(
                                "Portrait action button {}: dispatched on slot {}",
                                btn_idx,
                                hit.slot
                            );
                        } else {
                            let cmd2 = PlayerCommand::SelectPc {
                                pc_id,
                                append: ctrl_held,
                            };
                            dispatch_local_command(&host.transport, frame_cmds, &cmd2);
                            tracing::info!(
                                "Portrait action button {} disabled on slot {}; selecting PC",
                                btn_idx,
                                hit.slot
                            );
                        }
                    }
                    PortraitHitArea::TopScroll
                    | PortraitHitArea::BottomScroll
                    | PortraitHitArea::Visage => {
                        center_on_reselected_portrait_pc(
                            host, engine, local_seat, pc_id, ctrl_held, hit.area,
                        );
                        let cmd = PlayerCommand::SelectPc {
                            pc_id,
                            append: ctrl_held,
                        };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                        tracing::info!("Portrait select: slot {}, area {:?}", hit.slot, hit.area);
                    }
                    PortraitHitArea::QuickAction(_) => {
                        let cmd = PlayerCommand::SelectPc {
                            pc_id,
                            append: ctrl_held,
                        };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                        tracing::info!("Portrait select: slot {}, area {:?}", hit.slot, hit.area);
                    }
                    // Amulet / Guard / Trumpet only matter on burned portraits,
                    // which branch earlier; on a non-burned portrait these
                    // areas don't exist, but if the hit-tester returns them
                    // we fall back to a plain select rather than dropping
                    // the click.
                    PortraitHitArea::Amulet | PortraitHitArea::Guard | PortraitHitArea::Trumpet => {
                        let cmd = PlayerCommand::SelectPc {
                            pc_id,
                            append: ctrl_held,
                        };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                    }
                    PortraitHitArea::AlliedAction(_)
                    | PortraitHitArea::Pin
                    | PortraitHitArea::PageLeft
                    | PortraitHitArea::PageRight => {
                        unreachable!("allied portrait hit reached PC portrait handling")
                    }
                }
            }
        }
    }
}

fn portrait_action_dispatchable(
    shift_held: bool,
    profile_action: Action,
    live_action_enabled: bool,
) -> bool {
    if shift_held {
        profile_action != Action::NoAction
    } else {
        live_action_enabled
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortraitActionRightClick {
    Cancel,
    DropAmmo(u32),
}

fn portrait_action_right_click(
    clicked_action: Action,
    selected_action: Action,
    max_ammo: u16,
    is_double: bool,
) -> PortraitActionRightClick {
    // The original radio widget sends UnSelect for a selected button. For an
    // already-unselected finite-ammo button it sends DropSingleAmmo, or
    // DropSeveralAmmo for the repeated/double right-click event.
    if clicked_action == selected_action || max_ammo == 0 {
        PortraitActionRightClick::Cancel
    } else {
        PortraitActionRightClick::DropAmmo(if is_double { 5 } else { 1 })
    }
}

impl MouseCtx<'_> {
    /// Left-mouse-up on the world (no portrait hit): swordfight-gesture
    /// commit or the regular left-click resolver.
    fn on_world_click(&mut self, mx: i32, my: i32, is_double: bool) {
        let (engine, assets) = (self.engine, self.assets);
        let InputModifiers {
            shift: shift_held,
            plan: planning_held,
            ctrl: ctrl_held,
            ..
        } = self.modifiers;
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        // ── Engine-level LMB release ──
        // Prologue:
        //   ignore_next_drag = false;
        //   if (ignore_next_left_click) {
        //       ignore_next_left_click = false;
        //       cancel multi-selection state;
        //       if (!ctrl_held) return;
        //       target_drag = None;
        //   }
        //   next_left_double_is_simple = false;
        // Clearing `ignore_next_drag` on every LMB
        // release lets a subsequent drag fire again
        // once the button is re-pressed.
        host.frontend.input.accept_mouse_event(false, true);
        let mut swallow_click = false;
        if host.frontend.input.consume_suppressed_click() {
            // The next platform double-click is
            // already demoted at MouseDown via the
            // `next_left_double_is_simple` flag, so
            // there's nothing extra to do here.
            host.frontend.input.cancel_selection_gestures();
            if !ctrl_held {
                swallow_click = true;
            } else {
                host.frontend.input.gestures.target_drag = None;
            }
        }
        host.frontend.input.finish_click_dispatch();

        if !swallow_click
            && let Some(map_pt) = host
                .frontend
                .viewport
                .screen_to_map(engine_coordinates::ScreenPoint::new(mx as f32, my as f32))
        {
            if let Some(cmd) = host.frontend.resolve_tactical_target(map_pt) {
                dispatch_local_command(&host.transport, frame_cmds, &cmd);
                return;
            }
            let mut cmds = crate::game_input::resolve_world_left_click(
                host,
                engine,
                assets,
                map_pt,
                crate::game_input::ClickModifiers {
                    shift: shift_held,
                    planning: planning_held,
                    control: ctrl_held,
                    double: is_double,
                },
            );
            let queued_action = if planning_held {
                engine.planned_action_for_seat(host.transport.local_seat())
            } else {
                Action::NoAction
            };
            cmds =
                crate::game_input::queue_shift_click_commands(cmds, queued_action, planning_held);
            dispatch_local_commands(&host.transport, frame_cmds, &cmds);
        }
    }
}

impl MouseCtx<'_> {
    /// Right-mouse-up: deselection box completion, macro-recording commit,
    /// alt view-cone clear, minimap close, portrait right-click handling,
    /// or the map right-click resolver.
    fn on_right_mouse_up(&mut self, mx: i32, my: i32) {
        let (engine, assets) = (self.engine, self.assets);
        let portrait_cache = self.portrait_cache;
        let (screen_width, screen_height) = (self.screen_width, self.screen_height);
        let planning_held = self.modifiers.plan;
        let host = &mut *self.host;
        let frame_cmds = &mut *self.frame_cmds;
        let local_seat = host.transport.local_seat();
        let right_double_click = host.frontend.release_right_pointer();
        {
            if planning_held && engine.planned_action_for_seat(local_seat) != Action::NoAction {
                let cmd = PlayerCommand::CancelPlannedAction;
                dispatch_local_command(&host.transport, frame_cmds, &cmd);
                host.frontend.input.cancel_multi_unselection();
                host.frontend.input.accept_mouse_event(true, true);
                host.frontend.input.finish_click_dispatch();
                host.frontend.input.cancel_selection_gestures();
                host.frontend.cancel_touch_planning();
                return;
            }

            if host.frontend.cancel_tactical_target() {
                host.frontend.input.cancel_multi_unselection();
                return;
            }

            // When a UI widget grabbed focus earlier this
            // frame, the engine-level right-click is dropped.
            if !host.frontend.input.controls.has_focus {
                host.frontend.input.cancel_multi_unselection();
                return;
            }

            // While a macro is recording, right-click commits
            // (stop-recording-macro) and swallows the click.
            // Box-unselect, alt-view-cone clear, and the
            // map/portrait right-click resolver all wait for
            // the next right-click.
            if engine.is_recording_macro() {
                let cmd = PlayerCommand::StopRecordingMacro;
                dispatch_local_command(&host.transport, frame_cmds, &cmd);
                host.frontend.input.cancel_multi_unselection();
                host.frontend.input.accept_mouse_event(false, true);
                host.frontend.input.accept_mouse_event(true, false);
                host.frontend.input.finish_click_dispatch();
                host.frontend.input.cancel_selection_gestures();
                return;
            }

            if host.frontend.input.multi_unselection_active()
                && host.frontend.input.draw_multi_selection()
            {
                // Red deselection box was drawn — deselect PCs in area
                let cmd = PlayerCommand::BoxUnselect {
                    pt1: host.frontend.input.multi_selection_pt1(),
                    pt2: host.frontend.input.multi_selection_pt2(),
                };
                dispatch_local_command(&host.transport, frame_cmds, &cmd);
                tracing::info!(
                    "Box-deselect: {} PCs remain selected",
                    engine.selected_hero_ids().len()
                );
            } else if engine.is_alt_effective(&host.frontend.input) {
                // Alt+right-click while the view cone overlay
                // is active swallows the click:
                //   - permanent alt (lock on): unlocks alt
                //     without clearing the selected view
                //     element.
                //   - momentary alt: clears the selected view
                //     element.
                if engine.is_lock_alt() {
                    let cmd = PlayerCommand::SetLockAlt(false);
                    dispatch_local_command(&host.transport, frame_cmds, &cmd);
                } else {
                    host.frontend.set_selected_view_element(None);
                }
                host.frontend.input.cancel_multi_unselection();
            } else {
                host.frontend.input.cancel_multi_unselection();

                // Right-click on minimap closes it.
                if host
                    .frontend
                    .presentation
                    .engine_display
                    .minimap()
                    .is_displayed()
                    && host
                        .frontend
                        .presentation
                        .engine_display
                        .minimap()
                        .is_over_widget(engine_coordinates::ScreenPoint::new(mx as f32, my as f32))
                {
                    let cmd = PlayerCommand::MinimapRightClick;
                    dispatch_local_command(&host.transport, frame_cmds, &cmd);
                } else if let Some(hit) = ui_panel::hit_test_portrait_detailed(
                    &engine.presentation_view(),
                    local_seat,
                    portrait_cache,
                    screen_width,
                    screen_height,
                    mx as f32,
                    my as f32,
                ) {
                    if !matches!(hit.target, PortraitTarget::Pc(_)) {
                        let cmd = match hit.target {
                            PortraitTarget::AlliedGroup(group_id) => {
                                PlayerCommand::UnpinTacticalGroup { group_id }
                            }
                            PortraitTarget::AlliedSelection => {
                                PlayerCommand::ClearTacticalSelection
                            }
                            PortraitTarget::Pc(_) => unreachable!(),
                        };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                        return;
                    }
                    if let PortraitHitArea::QuickAction(slot) = hit.area {
                        let pc_id = hit.pc_id;
                        let cmd = PlayerCommand::DeleteMacro {
                            pc: Some(pc_id),
                            slot,
                        };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                        return;
                    }
                    // Original radio-button parity: right-clicking the selected
                    // action unselects it. Right-clicking an already-unselected
                    // finite-ammo action drops one; its repeated/double event
                    // requests five. Shift is unrelated to ammo amount.
                    let pc_id = hit.pc_id;
                    let armed_action = engine.selected_action_for_seat(local_seat);
                    let action_armed = matches!(
                        armed_action,
                        robin_engine::profiles::Action::Heal
                            | robin_engine::profiles::Action::Shield
                            | robin_engine::profiles::Action::BigShield
                    );
                    if !hit.is_burned
                        && let PortraitHitArea::ActionButton(btn_idx) = hit.area
                    {
                        let Some((clicked_action, max_ammo)) = engine
                            .get_entity(pc_id)
                            .and_then(|entity| entity.pc_data())
                            .and_then(|pc| assets.profile_manager.get_character(pc.profile_index))
                            .and_then(|profile| {
                                Some((
                                    *profile.actions.get(btn_idx as usize)?,
                                    *profile.action_max_ammo.get(btn_idx as usize)?,
                                ))
                            })
                        else {
                            tracing::warn!(
                                "Portrait right-click ignored: missing action {} for {:?}",
                                btn_idx,
                                pc_id
                            );
                            host.frontend.input.cancel_multi_unselection();
                            return;
                        };

                        match portrait_action_right_click(
                            clicked_action,
                            armed_action,
                            max_ammo,
                            right_double_click,
                        ) {
                            PortraitActionRightClick::Cancel => {
                                let cmd = PlayerCommand::CancelAction { pc_id };
                                dispatch_local_command(&host.transport, frame_cmds, &cmd);
                                tracing::info!(
                                    "Portrait right-click: cancel action on slot {}",
                                    hit.slot
                                );
                            }
                            PortraitActionRightClick::DropAmmo(amount) => {
                                let cmd = PlayerCommand::DropAmmo {
                                    pc_id,
                                    action_id: clicked_action as u32,
                                    amount,
                                };
                                dispatch_local_command(&host.transport, frame_cmds, &cmd);
                                tracing::info!(
                                    "Portrait right-click: drop {:?} x{} on slot {}",
                                    clicked_action,
                                    amount,
                                    hit.slot
                                );
                            }
                        }
                    } else if !hit.is_burned && action_armed {
                        // When the pointer is inside a non-burned
                        // portrait and a Heal/Shield/BigShield
                        // action is armed, right-click cancels the
                        // action regardless of which sub-widget
                        // (visage / scroll / etc.) is under the
                        // pointer.  Emit CancelAction for any
                        // non-`ActionButton` area while an action
                        // is armed.
                        if let Some(&actor_id) = engine.hero_selection(local_seat).first() {
                            let cmd = PlayerCommand::CancelAction { pc_id: actor_id };
                            dispatch_local_command(&host.transport, frame_cmds, &cmd);
                            tracing::info!(
                                "Portrait right-click while {:?} armed: cancel on slot {}",
                                armed_action,
                                hit.slot
                            );
                        }
                    } else if !hit.is_burned
                        && engine.hero_selection(local_seat).contains(&pc_id)
                        && matches!(
                            hit.area,
                            PortraitHitArea::TopScroll
                                | PortraitHitArea::BottomScroll
                                | PortraitHitArea::Visage
                        )
                    {
                        // A right-click on lower/upper/visage of
                        // an open (selected) non-burned portrait
                        // unselects the PC.  Use
                        // `TogglePcSelection` since we already
                        // verified the PC is in the selection.
                        let cmd = PlayerCommand::TogglePcSelection { pc_id };
                        dispatch_local_command(&host.transport, frame_cmds, &cmd);
                        tracing::info!("Portrait right-click: unselect PC on slot {}", hit.slot);
                    }
                    // Other portrait right-click areas: swallow
                    // the click (don't fall through to map).
                } else {
                    let cmds = crate::game_input::resolve_right_click(engine, local_seat);
                    dispatch_local_commands(&host.transport, frame_cmds, &cmds);
                }
            }

            // Clean up: wipe the `IgnoreMouseEvent` flags and
            // the multi-selection state so the next frame
            // starts with a clean slate.  The macro-recording
            // short-circuit above already clears these;
            // duplicating the clears on the non-recording path
            // keeps the "flags are zero at end of RMB release"
            // invariant even when `resolve_right_click` ran.
            host.frontend.input.accept_mouse_event(true, true);
            host.frontend.input.finish_click_dispatch();
            host.frontend.input.cancel_selection_gestures();
        }
    }
}

/// Drive the pause menu over this frame's events and react to its outcome.
///
/// The live-gameplay context already carries every borrow the menu and the
/// side tasks it opens need; only the per-frame close flag and the event
/// batch travel separately.
pub(super) fn handle_pause_menu_events(
    context: &mut LiveGameplayContext<'_>,
    pause_closed_this_frame: &mut bool,
    events: &[GameEvent],
) -> HandlerAction {
    let engine: &Engine = context.engine;
    let assets: &engine_api::LevelAssets = context.assets;
    let host: &mut Host = &mut *context.host;
    let callbacks: &mut RustCallbacks = &mut *context.callbacks;
    let event_pump: &mut GameWindow = &mut *context.window;
    let renderer: &mut Renderer = &mut context.presentation.renderer;
    let menu_resources: &mut Option<IngameMenuResources> = &mut context.resources.menu;
    let audio_backend: &mut Option<PlatformAudioBackend> = &mut context.audio.backend;
    let sample_loader: &SampleLoader = &context.audio.sample_loader;
    let threaded_input: &mut ThreadedInput = &mut context.input.threaded;
    let input_translator: &mut InputTranslator = &mut context.input.translator;
    let pause_menu: &mut Option<PauseMenu> = &mut context.ui.pause_menu;
    let active_ui_task: &mut Option<ActiveUiTask> = &mut context.ui.active_ui_task;
    if active_ui_task.is_some() {
        return HandlerAction::Proceed;
    }
    // ── Pause menu event handling ──
    // The menu state machine owns all keyboard/mouse input while the
    // game is paused. We feed it the same events the game loop sees
    // and react to its outcome.
    let mut pause_outcome: Option<PauseMenuOutcome> = None;
    if let Some(menu) = pause_menu.as_mut() {
        let authoritative_transition_enabled =
            host.transport.authoritative_transition_actions_enabled();
        menu.set_authoritative_transition_actions_enabled(authoritative_transition_enabled);
        let transform = crate::ingame_menu::layout::MenuTransform::for_renderer(renderer);
        for event in events {
            let backend = audio_backend
                .as_mut()
                .map(|b| b as &mut dyn crate::sound::AudioBackend);
            match menu.handle_event_with_audio(
                event,
                transform,
                crate::ingame_menu::widget_bridge::ScreenAudio {
                    sound: Some(&mut host.audio.sound),
                    backend,
                    sample_loader: Some(sample_loader),
                },
            ) {
                PauseMenuOutcome::Pending => {}
                other => {
                    pause_outcome = Some(other);
                    break;
                }
            }
        }
    }
    if let Some(outcome) = pause_outcome {
        match outcome {
            PauseMenuOutcome::Pending => {}
            PauseMenuOutcome::Continue => {
                *pause_menu = None;
                *pause_closed_this_frame = true;
                renderer.clear_frozen_scene();
                host.frontend
                    .reset_interaction(crate::host::InteractionReset::ModalClosed);
                threaded_input.reset_input_state();
                input_translator.reset_state();
                callbacks.emit_app_effect(AppEffect::SetSoundMode(SoundMode::Mission));
                // Forward a MSG_MOUSE_MOVED at the current cursor
                // position so HUD hover state is re-evaluated on the
                // first frame after the menu closes.
                threaded_input.queue_mouse_motion_resync();
            }
            PauseMenuOutcome::OpenSherwoodTrading => {
                match request_sherwood_trading_panel(host, engine, &assets.profile_manager) {
                    Ok(()) => {
                        *pause_menu = None;
                        *pause_closed_this_frame = true;
                        renderer.clear_frozen_scene();
                        host.frontend
                            .reset_interaction(crate::host::InteractionReset::ModalClosed);
                        threaded_input.reset_input_state();
                        input_translator.reset_state();
                        callbacks.emit_app_effect(AppEffect::SetSoundMode(SoundMode::Mission));
                    }
                    Err(reason) => {
                        // The row was admitted when the menu opened, but the
                        // host/rule/location can change before activation.
                        // Revalidation keeps the stale button fail-closed.
                        tracing::warn!(?reason, "pause-menu Sherwood trading request rejected");
                        if let Some(menu) = pause_menu.as_mut() {
                            menu.reset_after_side_menu();
                        }
                    }
                }
            }
            PauseMenuOutcome::OpenCampaignManager => {
                let resources = menu_resources
                    .as_mut()
                    .expect("campaign manager requires menu resources");
                *active_ui_task = Some(ActiveUiTask::CampaignManager(
                    campaign_map::CampaignMapModalState::new_browser(
                        host.application_context(),
                        renderer,
                        engine.campaign(),
                        &assets.profile_manager,
                        resources,
                    ),
                ));
            }
            PauseMenuOutcome::OpenReportBug => {
                // The pause menu stays up behind the screen, so cancelling a
                // report returns to it exactly as Save/Load does.
                let resources = required_menu_resources(menu_resources, "pause-menu Report a bug");
                let multiplayer = host.transport.net().is_some();
                *active_ui_task = Some(ActiveUiTask::BugReport(
                    crate::ingame_menu::bug_report::BugReportModalState::new(
                        event_pump,
                        renderer,
                        resources,
                        multiplayer,
                    ),
                ));
            }
            PauseMenuOutcome::OpenOptions => {
                // Opening options from the in-game menu displays the options menu.
                let resources = required_menu_resources(menu_resources, "pause-menu Options");
                let (
                    profile_id,
                    graphic_config,
                    profile_gameplay_config,
                    multiplayer_config,
                    profile_sound_config,
                ) = host
                    .application_context()
                    .with_active_profile(|profile| {
                        (
                            profile.id,
                            profile.graphic_config.clone(),
                            profile.gameplay_config,
                            profile.multiplayer_config,
                            profile.sound_config,
                        )
                    })
                    .unwrap_or_else(|error| {
                        panic!("in-game Options requires an active profile: {error}")
                    });
                // Replay headers and multiplayer snapshots own deterministic
                // simulation toggles. Seed those rows from the active mission
                // rather than a potentially stale local profile.
                let mut gameplay_config = profile_gameplay_config;
                gameplay_config.fix_hard_reaction_times =
                    engine.sim_config().fix_hard_reaction_times;
                gameplay_config.enable_unbinding = engine.sim_config().enable_unbinding;
                gameplay_config.clean_hands_npc_kills_invalidate =
                    engine.sim_config().clean_hands_npc_kills_invalidate;
                gameplay_config.exclude_starting_dead_soldiers_from_preserved_lives = engine
                    .sim_config()
                    .exclude_starting_dead_soldiers_from_preserved_lives;
                gameplay_config.exclude_required_kills_from_preserved_lives = engine
                    .sim_config()
                    .exclude_required_kills_from_preserved_lives;
                gameplay_config.reusable_cloaks = engine.sim_config().reusable_cloaks;
                gameplay_config.item_gameplay = engine.sim_config().item_gameplay;
                gameplay_config.noise_distraction_feedback =
                    engine.sim_config().noise_distraction_feedback;
                gameplay_config.sherwood_trading = engine.sim_config().sherwood_trading;
                gameplay_config.enable_timed_missions = engine.sim_config().enable_timed_missions;
                gameplay_config.enable_dynamic_ambience =
                    engine.sim_config().enable_dynamic_ambience;
                gameplay_config.diplomacy = engine.sim_config().diplomacy;
                gameplay_config.npc_faction_wars = engine.sim_config().npc_faction_wars;
                gameplay_config.more_combat_gestures = engine.sim_config().more_combat_gestures;
                gameplay_config.gesture_quality_damage = engine.sim_config().gesture_quality_damage;
                gameplay_config.fog_of_war = engine.sim_config().fog_of_war;
                let mut sound_config = profile_sound_config;
                sound_config.amount_of_speaking = engine.sim_config().amount_of_speaking;
                *active_ui_task = Some(ActiveUiTask::Options(OptionsTaskState::new(
                    host.application_context(),
                    event_pump,
                    renderer,
                    resources,
                    OptionsSeed {
                        profile_id,
                        difficulty: engine.sim_config().difficulty,
                        graphic: graphic_config,
                        gameplay: gameplay_config,
                        profile_gameplay: profile_gameplay_config,
                        multiplayer: multiplayer_config,
                        sound: sound_config,
                        profile_sound: profile_sound_config,
                        keys: host.frontend.preferences().key_config().clone(),
                        custom_keys: host.frontend.preferences().custom_key_config().clone(),
                        host_gameplay_rules_editable: host.transport.local_seat()
                            == engine_player_command::PlayerId::HOST,
                    },
                )));
            }
            PauseMenuOutcome::OpenLoad | PauseMenuOutcome::OpenSave => {
                let mode = if outcome == PauseMenuOutcome::OpenLoad {
                    SaveLoadMode::Load
                } else {
                    SaveLoadMode::Save
                };
                required_menu_resources(menu_resources, "pause-menu save/load picker");
                let campaign = engine.campaign();
                let mission_id = current_mission_id(campaign, &assets.profile_manager);
                let detailed_metadata = host
                    .application_context()
                    .with_active_profile(|profile| profile.gameplay_config.detailed_save_metadata)
                    .unwrap_or_else(|error| {
                        panic!("pause-menu save/load requires an active profile: {error}")
                    });
                *active_ui_task = Some(ActiveUiTask::SaveLoad(SaveLoadTaskState::new(
                    event_pump,
                    renderer,
                    &mut callbacks.save_manager,
                    mission_id,
                    detailed_metadata,
                    mode,
                    host.transport.net().is_some(),
                )));
            }
            PauseMenuOutcome::Restart => {
                callbacks.emit_app_effect(AppEffect::SetSoundMode(SoundMode::Mission));
                if host.transport.net().is_some() {
                    assert_eq!(
                        host.transport.local_seat(),
                        robin_engine::player_command::PlayerId::HOST,
                        "multiplayer client activated disabled Restart button"
                    );
                    callbacks.queue_operation(SaveLoadRequest::LoadRestart);
                    *pause_menu = None;
                    *pause_closed_this_frame = true;
                    renderer.clear_frozen_scene();
                    host.frontend
                        .reset_interaction(crate::host::InteractionReset::ModalClosed);
                    threaded_input.reset_input_state();
                    input_translator.reset_state();
                    return HandlerAction::Proceed;
                }
                // Single-player reloads the same mission directly.
                return HandlerAction::Exit(GameCode::LevelRestart);
            }
            PauseMenuOutcome::Quit => {
                // Show the "really quit?" Yes/No prompt.
                let resources =
                    required_menu_resources(menu_resources, "pause-menu Quit confirmation");
                let msg = resources.menu_text.get(resources::MT_MSG_REALLY_QUIT);
                *active_ui_task = Some(ActiveUiTask::Quit(ingame_menu::YesNoModalState::new(
                    event_pump, renderer, resources, msg,
                )));
            }
        }
    }

    HandlerAction::Proceed
}

/// Dispatch a left-click on one of the three corner HUD buttons.
///
/// * Clock — gated on an active PC selection.  If not recording, pick
///   an empty slot with `choose_recording_place` and arm recording;
///   if already recording, rotate to the next slot.
/// * Sight — lock the alt-held flag so the view-cone overlay stays up.
/// * QuickStart — disabled during recording; otherwise launch all PCs'
///   slot-0 macros.
pub(super) fn dispatch_corner_button_left_click(
    btn: crate::corner_hud::CornerButton,
    engine: &Engine,
    game: &mut Game,
    host: &mut Host,
    frame_cmds: &mut FrameCommands,
) {
    let local_seat = host.transport.local_seat();
    match btn {
        CornerButton::Clock => {
            if engine.hero_selection(local_seat).is_empty() {
                return;
            }
            if !engine.is_recording_macro() {
                // Pick the first slot where no selected PC already
                // has a macro recorded.
                let slot = choose_recording_place(engine, local_seat);
                game.level_of_qa = slot as u16;
                let cmd = PlayerCommand::StartRecordingMacro { pc: None, slot };
                dispatch_local_command(&host.transport, frame_cmds, &cmd);
            } else {
                let next = ((game.level_of_qa as usize + 1)
                    % robin_engine::macro_store::NUMBER_OF_QA_MEMORY)
                    as u8;
                game.level_of_qa = next as u16;
                let cmd = PlayerCommand::ChangeQaMemory { slot: next };
                dispatch_local_command(&host.transport, frame_cmds, &cmd);
            }
        }
        CornerButton::Sight => {
            let cmd = PlayerCommand::SetLockAlt(true);
            dispatch_local_command(&host.transport, frame_cmds, &cmd);
        }
        CornerButton::QuickStart => {
            if engine.is_recording_macro() {
                return;
            }
            let cmd = PlayerCommand::StartMacro { pc: None, slot: 0 };
            dispatch_local_command(&host.transport, frame_cmds, &cmd);
        }
    }
}

/// Dispatch a right-click on one of the three corner HUD buttons.
///
/// * Clock — drop all slot-0 macros.
/// * Sight — clear the alt-lock and the selected view element.
/// * QuickStart — drop all slot-0 macros (same as Clock).
pub(super) fn dispatch_corner_button_right_click(
    btn: crate::corner_hud::CornerButton,
    host: &mut Host,
    frame_cmds: &mut FrameCommands,
) {
    match btn {
        CornerButton::Clock | CornerButton::QuickStart => {
            // `apply_delete_macro` calls `stop_recording_macro` first
            // (commands.rs), so the engine's `qa_recording_for` is
            // cleared inline — no host-side flag to twiddle.
            let cmd = PlayerCommand::DeleteMacro { pc: None, slot: 0 };
            dispatch_local_command(&host.transport, frame_cmds, &cmd);
        }
        CornerButton::Sight => {
            let unlock = PlayerCommand::SetLockAlt(false);
            dispatch_local_command(&host.transport, frame_cmds, &unlock);
            // `selected_view_element` is host-side UI state — clear
            // locally, no PlayerCommand needed.
            host.frontend.set_selected_view_element(None);
        }
    }
}

/// Pick the first QA memory slot that *no* currently-selected PC has
/// already populated.  Defaults to slot 0 when every slot is taken.
pub(super) fn choose_recording_place(
    engine: &Engine,
    local_seat: engine_player_command::PlayerId,
) -> u8 {
    let selected = engine.hero_selection(local_seat);
    for slot in 0..robin_engine::macro_store::NUMBER_OF_QA_MEMORY as u8 {
        let taken = selected.iter().any(|&pc| engine.has_quick_action(pc, slot));
        if !taken {
            return slot;
        }
    }
    0
}

fn defer_multiplayer_campaign_exit(host: &mut Host, mission_id: u32) -> bool {
    let Some(net) = host.transport.net() else {
        return false;
    };
    assert_eq!(
        host.transport.local_seat(),
        robin_engine::player_command::PlayerId::HOST,
        "only the multiplayer host can launch the selected campaign mission"
    );
    assert!(
        host.transport.pending_campaign_exit().is_none(),
        "a Sherwood campaign transition is already deferred"
    );
    let origin_frame = net.frame_cursor.load(std::sync::atomic::Ordering::Relaxed);
    host.transport
        .defer_campaign_exit(crate::main_entry::PendingMultiplayerCampaignExit {
            not_before_frame: origin_frame
                .saturating_add(robin_engine::multiplayer::INPUT_DELAY_FRAMES)
                .saturating_add(1),
            mission_id,
        });
    true
}

/// Start-up message the Sherwood `GoToExit` control sends the script on a
/// single press. The script's `ProcessMessage` answers 1000 with
/// `SendToDeploymentZone` for every selected PC.
const GO_TO_EXIT_STARTUP_MESSAGE: i32 = 1000;

/// What the frame's press did to the Sherwood rail.
enum SherwoodRailPress {
    /// A live control was pressed, together with its multi-click count.
    Button(SherwoodHudClick),
    /// A control owns these pixels but its gate is closed: the press is
    /// consumed instead of walking the men behind the rail.
    Claimed,
    /// The press belongs to the world or another surface.
    Missed,
}

/// The shared padded hit policy applied to each offered Sherwood button, in
/// draw order. A closed gate still owns its pixels: callers consume a press as
/// `Claimed` rather than passing it to the world.
pub(super) fn sherwood_button_at(
    layout: &SherwoodHudLayout,
    x: i32,
    y: i32,
    rail: SherwoodRail,
    enable: SherwoodButtonEnable,
) -> Option<SherwoodButton> {
    use crate::touch_plan_hud::touch_target_hit;
    rail.visible()
        .find(|button| enable.is_enabled(*button) && touch_target_hit(layout.rect(*button), x, y))
}

/// Hover uses the same padded rects, gate open or closed, so a tooltip still
/// names the button under a finger at the edge of its target.
pub(super) fn sherwood_hover_at(
    layout: &SherwoodHudLayout,
    x: i32,
    y: i32,
    rail: SherwoodRail,
) -> Option<SherwoodButton> {
    use crate::touch_plan_hud::touch_target_hit;
    rail.visible()
        .find(|button| touch_target_hit(layout.rect(*button), x, y))
}

fn sherwood_claims_at(layout: &SherwoodHudLayout, x: i32, y: i32, rail: SherwoodRail) -> bool {
    use crate::touch_plan_hud::touch_target_hit;
    layout
        .occupied(rail)
        .into_iter()
        .any(|rect| touch_target_hit(rect, x, y))
}

/// Match the frame's first left press against the Sherwood rail.
fn sherwood_rail_press(
    events: &[GameEvent],
    layout: &SherwoodHudLayout,
    rail: SherwoodRail,
    enable: SherwoodButtonEnable,
) -> SherwoodRailPress {
    for event in events {
        let GameEvent::MouseDown(mx, my, 1 /* left */, count) = *event else {
            continue;
        };
        if let Some(button) = sherwood_button_at(layout, mx, my, rail, enable) {
            return SherwoodRailPress::Button(SherwoodHudClick::new(button, count));
        }
        if sherwood_claims_at(layout, mx, my, rail) {
            return SherwoodRailPress::Claimed;
        }
    }
    SherwoodRailPress::Missed
}

/// Whether a mouse release belongs to the Sherwood HUD rather than the world.
///
/// The rail's press is consumed on MouseDown (`sherwood_rail_press`); the paired
/// MouseUp normally arrives in a later frame with no press to claim it. Without
/// this check it falls through `on_left_mouse_up` to `on_world_click` and walks
/// the selection to the pixel under the button instead of the deployment zone.
fn sherwood_release_is_hud_owned(
    events: &[GameEvent],
    layout: &SherwoodHudLayout,
    rail: SherwoodRail,
) -> bool {
    events.iter().any(|event| {
        matches!(event, GameEvent::MouseUp(x, y, 1) if sherwood_claims_at(layout, *x, *y, rail))
    })
}

/// Commands one press on the Sherwood `GoToExit` control issues.
///
/// A single press walks the selection: the script records one walking order
/// per selected PC. The double press keeps that recorded destination and
/// accelerates it with [`PlayerCommand::MakePcFast`], the same run variant the
/// world double-click dispatches — no second message and no second timer.
fn go_to_exit_commands(
    click: SherwoodHudClick,
    selection: &[engine_element::EntityId],
) -> Vec<PlayerCommand> {
    if click.button != SherwoodButton::GoToExit {
        panic!("go_to_exit_commands received a {:?} press", click.button);
    }
    if click.is_double() {
        return selection
            .iter()
            .map(|&pc_id| PlayerCommand::MakePcFast { pc_id })
            .collect();
    }
    vec![PlayerCommand::DispatchStartupMessage {
        msg: GO_TO_EXIT_STARTUP_MESSAGE,
        arg1: 0,
        arg2: 0,
    }]
}

/// Handle the Sherwood-only HUD buttons
/// (DisplayCampaignMap / GoToExit / StartMission / QuitMission).
///
/// Returns `HandlerAction::Continue` if the caller should restart the
/// outer-loop iteration (button consumed input), `Exit(code)` if the
/// caller should return that `GameCode` from `run_mission`
/// (StartMission), or `Proceed` to continue with the rest of the
/// frame.
pub(super) fn handle_sherwood_hud_buttons(
    ctx: SherwoodCtx<'_>,
    frame_cmds: &mut FrameCommands,
    events: &[GameEvent],
    sherwood_layout: &SherwoodHudLayout,
) -> HandlerAction {
    let SherwoodCtx {
        game,
        engine,
        host,
        callbacks,
        assets,
        portrait_cache,
        window: event_pump,
        renderer,
        menu_resources,
        flow: sherwood_flow,
        enable: sherwood_enable,
        rail: sherwood_rail,
    } = ctx;
    // The replicated engine mode is authoritative: a mode command admitted
    // over HTTP or the wire updates the engine at its frame, never this
    // host-local persistent flag (only the local mission-description UI
    // sets both). Mirror the engine value before any gate reads it, so a
    // conversion started by a driver or a peer opens the same HUD gate a
    // local click does. A locally dispatched choice sets the flag
    // optimistically when it stages the same command; the tick admits it
    // and the next frame's mirror agrees.
    game.set_men_to_blazon_conversion(engine.is_men_to_blazon_conversion_mode());
    // Presence comes from campaign state, every frame, before any early return:
    // a multiplayer client and a mid-Sherwood load must draw the same rail as
    // the host. The StartMission gate is part of presence now, so compute the
    // live requirements (or blazon-conversion) answer here too.
    let (has_next_mission, start_ready) = {
        let campaign = engine.campaign();
        let has_next = campaign.next_mission_idx.is_some();
        let ready = if game.is_men_to_blazon_conversion() {
            campaign.next_mission_idx.is_some_and(|idx| {
                campaign.can_convert_merry_men_to_blazons(idx, &assets.profile_manager)
            })
        } else {
            campaign.mission_requirements_met(&assets.profile_manager)
        };
        (has_next, ready)
    };
    *sherwood_rail = SherwoodRail::from_campaign(
        game.is_sherwood,
        has_next_mission,
        start_ready,
        assets.scripts.mission_name.as_deref(),
    );
    if host.transport.net().is_some()
        && host.transport.local_seat() != robin_engine::player_command::PlayerId::HOST
    {
        // Sherwood campaign state is host-authored. Clients keep simulating
        // and receive the eventual authoritative mission transition.
        return HandlerAction::Proceed;
    }
    if !game.is_sherwood {
        *sherwood_enable = SherwoodButtonEnable::in_mission(
            engine.mission().mission_won && game.is_start_mission_effectively_enabled(),
        );
        for event in events {
            let GameEvent::MouseDown(mx, my, 1, _) = *event else {
                continue;
            };
            match sherwood_button_at(sherwood_layout, mx, my, *sherwood_rail, *sherwood_enable) {
                Some(SherwoodButton::StartMission) => {
                    if let Some(resources) = menu_resources.as_ref() {
                        *sherwood_flow = Some(SherwoodCampaignFlow::Confirmation {
                            state: ingame_menu::YesNoModalState::new(
                                event_pump,
                                renderer,
                                resources,
                                resources.menu_text.get(resources::MT_MSG_LEAVE_MISSION_NOW),
                            ),
                            action: SherwoodConfirmationAction::LeaveWonMission,
                        });
                    } else {
                        dispatch_local_command(
                            &host.transport,
                            frame_cmds,
                            &PlayerCommand::QuitMissionRequested,
                        );
                    }
                    return HandlerAction::Continue;
                }
                Some(SherwoodButton::QuitMission) => {
                    // Abandoning a live mission: the shared mission-state
                    // popup asks for confirmation in the question of the
                    // state it opens in (abort while unfinished, leave once
                    // won), and its Completed result dispatches
                    // `QuitMissionRequested` through the same path the
                    // scripted leave prompt uses.
                    host.effects
                        .request_signal(crate::host::HostSignal::MissionStatePopup);
                    return HandlerAction::Continue;
                }
                _ => {
                    // An offered control whose gate is closed still owns its
                    // pixels: consume the click instead of walking the men.
                    if sherwood_claims_at(sherwood_layout, mx, my, *sherwood_rail) {
                        return HandlerAction::Continue;
                    }
                }
            }
        }
        return HandlerAction::Proceed;
    }
    sherwood_enable.sherwood_trading = game.is_sherwood
        && sherwood_trading_access(host, engine, &assets.profile_manager)
            .validate()
            .is_ok();
    sherwood_enable.perks_panel = game.is_sherwood;
    // ── Sherwood HUD buttons ──
    //
    // Hit-test the Sherwood-only DisplayCampaignMap / GoToExit /
    // StartMission / QuitMission rects.  The enable mask decides
    // which buttons are live — see
    // `SherwoodButtonEnable::{pre_commit,post_commit}`.
    //
    // Live-refresh the `start_mission` gate every frame when a
    // mission has been committed — driven by portrait-bar changes,
    // reshuffled mission team, etc.
    if game.is_sherwood && !game.persistent.campaign_map_active {
        let men_to_blazon = game.is_men_to_blazon_conversion();
        // Snapshot everything we need before we re-borrow the engine
        // for `are_selected_pc_in_mission_team`, which also walks the
        // campaign through `engine.campaign()`.
        let (has_next_mission, requirements_met, can_convert_merry_men) = {
            let campaign = engine.campaign();
            let has_next = campaign.next_mission_idx.is_some();
            let requirements_met = campaign.mission_requirements_met(&assets.profile_manager);
            // Pass the *next* mission (not the blazon mission) to
            // the merry-men-to-blazons check.
            let can_convert = campaign
                .next_mission_idx
                .map(|idx| campaign.can_convert_merry_men_to_blazons(idx, &assets.profile_manager))
                .unwrap_or(false);
            (has_next, requirements_met, can_convert)
        };
        // The men-to-blazon arm runs unconditionally; the non-
        // men-to-blazon arm is gated on having a next mission armed.
        // Run the button-state refresh whenever we're in
        // men-to-blazon conversion or have a next mission armed.
        if men_to_blazon || has_next_mission {
            // Propagate the temp-disable flags into the Sherwood HUD
            // enable mask each frame so the PC-guarded hourglass
            // transient suppression (set by `disable_*_mission_temp`
            // in `Game::perform_hourglass_inner`) actually disables
            // Start / Quit visually.
            let start_disabled_temp = game.start_mission_disabled_temp();
            let quit_disabled_temp = game.quit_mission_disabled_temp();
            sherwood_enable.apply_update_mission_team(
                men_to_blazon,
                can_convert_merry_men,
                requirements_met,
                start_disabled_temp,
                quit_disabled_temp,
            );
            // Sherwood branch of the delayed portraits refresh.
            // Runs every frame so GoToExit tracks the live selection
            // (men recruited, selected, or already committed to the
            // upcoming mission) without waiting for a commit-level
            // transition.
            let selected_count = engine.hero_selection(host.transport.local_seat()).len();
            let selected_pc_in_mission_team = engine.are_selected_pc_in_mission_team();
            sherwood_enable.apply_update_go_to_exit(
                has_next_mission,
                selected_count,
                selected_pc_in_mission_team,
            );
        }
    }

    if game.is_sherwood && !game.persistent.campaign_map_active {
        let click =
            match sherwood_rail_press(events, sherwood_layout, *sherwood_rail, *sherwood_enable) {
                SherwoodRailPress::Button(click) => click,
                SherwoodRailPress::Claimed => return HandlerAction::Continue,
                SherwoodRailPress::Missed => {
                    // The paired MouseUp carries no press to claim it. The rail
                    // owns those pixels, so swallow the release before the
                    // world-click resolver can walk the selection to the
                    // button's pixel instead of the deployment zone.
                    if sherwood_release_is_hud_owned(events, sherwood_layout, *sherwood_rail) {
                        return HandlerAction::Continue;
                    }
                    return HandlerAction::Proceed;
                }
            };
        match click.button {
            SherwoodButton::DisplayCampaignMap => {
                // Raise the map again so the player can change
                // their selection.  Only set `campaign_map_active`
                // here; `campaign_map_displayed` flips when the
                // overlay actually opens (see
                // `handle_sherwood_campaign_map_overlay`).
                game.show_campaign_map();
                return HandlerAction::Continue;
            }
            SherwoodButton::QuitMission => {
                // QuitMission in Sherwood mode prompts
                // REALLY_RETURN_TO_MAP, then on Yes re-raises the
                // campaign map without leaving Sherwood. The committed
                // mission stays committed: cancelling re-opens the map so
                // another mission can be picked, it does not un-select.
                if let Some(resources) = menu_resources.as_ref() {
                    let msg = resources
                        .menu_text
                        .get(resources::MT_MSG_REALLY_RETURN_TO_MAP);
                    *sherwood_flow = Some(SherwoodCampaignFlow::Confirmation {
                        state: ingame_menu::YesNoModalState::new(
                            event_pump, renderer, resources, msg,
                        ),
                        action: SherwoodConfirmationAction::ReturnToMap,
                    });
                    return HandlerAction::Continue;
                }
                game.show_campaign_map();
                return HandlerAction::Continue;
            }
            SherwoodButton::StartMission => {
                // StartMission in Sherwood mode prompts
                // REALLY_START_MISSION (or REALLY_CONVERT_PEASANTS
                // in men-to-blazon mode), then serializes Sherwood
                // and exits to the picked mission.
                let prompt_id = if game.is_men_to_blazon_conversion() {
                    resources::MT_MSG_REALLY_CONVERT_PEASANTS
                } else {
                    resources::MT_MSG_REALLY_START_MISSION
                };
                if let Some(resources) = menu_resources.as_ref() {
                    let msg = resources.menu_text.get(prompt_id);
                    *sherwood_flow = Some(SherwoodCampaignFlow::Confirmation {
                        state: ingame_menu::YesNoModalState::new_mission_start_confirmation(
                            event_pump, renderer, resources, msg,
                        ),
                        action: SherwoodConfirmationAction::StartMission {
                            men_to_blazon: game.is_men_to_blazon_conversion(),
                        },
                    });
                    return HandlerAction::Continue;
                }
                if game.is_men_to_blazon_conversion() {
                    // Men-to-blazon branch: unselect everyone, run
                    // the peasants-to-blazons conversion, then
                    // re-open the campaign map and stay in
                    // Sherwood (no mission launch, no Sherwood
                    // serialise).
                    dispatch_local_command(
                        &host.transport,
                        frame_cmds,
                        &PlayerCommand::UnselectAllPcs,
                    );
                    dispatch_local_command(
                        &host.transport,
                        frame_cmds,
                        &PlayerCommand::CampaignConvertSelectedPeasantsToBlazons,
                    );
                    // The next frame re-opens the Sherwood
                    // campaign map overlay so the player can pick
                    // another mission or exit.
                    game.persistent.campaign_map_active = true;
                    game.persistent.campaign_map_displayed = true;
                    // Clear the conversion flag.  Our persistent
                    // flag survives the overlay round-trip; reset
                    // so a follow-up StartMission click launches a
                    // real mission instead of attempting another
                    // (now empty) conversion pass.
                    game.set_men_to_blazon_conversion(false);
                    dispatch_local_command(
                        &host.transport,
                        frame_cmds,
                        &PlayerCommand::SetMenToBlazonConversionMode { on: false },
                    );
                    return HandlerAction::Continue;
                }
                let mission_id = current_mission_id(engine.campaign(), &assets.profile_manager);
                // Harvest Sherwood's production-sector state into
                // the campaign before exiting.  Executed with the
                // Sherwood engine still live so current bonus
                // counts + PC occupants are captured.
                dispatch_local_command(
                    &host.transport,
                    frame_cmds,
                    &PlayerCommand::CampaignHarvestProductionSectorState,
                );
                if defer_multiplayer_campaign_exit(host, mission_id) {
                    return HandlerAction::Proceed;
                }
                callbacks.queue_operation(SaveLoadRequest::Sherwood { mission_id });
                return HandlerAction::Exit(GameCode::LevelInterrupted);
            }
            SherwoodButton::GoToExit => {
                // The single press dispatches engine message 1000 to
                // the StartUp script; the Sherwood StartUp handler
                // walks every selected PC to the deployment zone tied
                // to the selected next mission, so the cross-mission
                // element lookup lives script-side and no Rust-side
                // registry is needed.
                //
                // The second press of the pair keeps that destination
                // and accelerates it with the same `MakePcFast` the
                // world double-click uses: the script records a single
                // walking order per press, so re-dispatching 1000 would
                // roll a fresh random deployment point instead of
                // running to the one the first press already chose.
                let local_seat = host.transport.local_seat();
                let cmds = go_to_exit_commands(click, engine.hero_selection(local_seat));
                dispatch_local_commands(&host.transport, frame_cmds, &cmds);
                return HandlerAction::Continue;
            }
            SherwoodButton::SherwoodTrading => {
                if let Err(reason) =
                    request_sherwood_trading_panel(host, engine, &assets.profile_manager)
                {
                    tracing::warn!(?reason, "live Sherwood trading button request rejected");
                }
                return HandlerAction::Continue;
            }
            SherwoodButton::PerksPanel => {
                let Some(resources) = menu_resources.as_ref() else {
                    tracing::warn!("Sherwood perks: menu resources unavailable — skipped");
                    return HandlerAction::Continue;
                };
                let (rows, clovers) = ingame_menu::campaign_rows(
                    engine.campaign(),
                    &assets.profile_manager,
                    portrait_cache,
                    &resources.menu_text,
                );
                *sherwood_flow = Some(SherwoodCampaignFlow::PerksPanel {
                    state: ingame_menu::PerksPanelModalState::new(
                        event_pump, renderer, resources, rows, clovers,
                    ),
                });
                return HandlerAction::Continue;
            }
        }
    }

    HandlerAction::Proceed
}

/// Mission borrows shared by the Sherwood HUD buttons and the Sherwood
/// campaign-map overlay.
pub(super) struct SherwoodCtx<'a> {
    pub(super) game: &'a mut Game,
    pub(super) engine: &'a mut Engine,
    pub(super) host: &'a mut Host,
    pub(super) callbacks: &'a mut RustCallbacks,
    pub(super) assets: &'a engine_api::LevelAssets,
    pub(super) portrait_cache: &'a PortraitCache,
    pub(super) window: &'a mut GameWindow,
    pub(super) renderer: &'a mut Renderer,
    pub(super) menu_resources: &'a mut Option<IngameMenuResources>,
    pub(super) flow: &'a mut Option<SherwoodCampaignFlow>,
    pub(super) enable: &'a mut SherwoodButtonEnable,
    pub(super) rail: &'a mut SherwoodRail,
}

/// Presentation resources only the campaign-map overlay's modals need.
pub(super) struct SherwoodModalResources<'a> {
    pub(super) cursor_res: &'a mut ResourceManager,
    pub(super) cursor_renderer: &'a mut CursorRenderer,
    pub(super) text_res: &'a mut ResourceManager,
    pub(super) campaign_map: &'a mut CampaignMapState,
}

/// Authoritative side effects of a confirmed Sherwood confirmation modal.
///
/// `mission_id` is supplied lazily: only the normal mission start resolves it,
/// preserving the original requirement (and panic) for a campaign with no
/// current mission. Extracted from the renderer-bound modal tick so every
/// confirmation arm can be driven and asserted in a GPU-free test.
fn dispatch_sherwood_confirmation(
    action: SherwoodConfirmationAction,
    mission_id: impl FnOnce() -> u32,
    game: &mut Game,
    host: &mut Host,
    frame: &mut MissionFrame,
    callbacks: &mut RustCallbacks,
) -> HandlerAction {
    match action {
        SherwoodConfirmationAction::LeaveWonMission => {
            dispatch_local_command(
                &host.transport,
                &mut frame.stage_commands(),
                &PlayerCommand::QuitMissionRequested,
            );
            HandlerAction::Proceed
        }
        SherwoodConfirmationAction::ReturnToMap => {
            // The mission stays committed; the map re-opens on
            // top so another can be picked. Re-selecting here
            // used to hit the history-replay assertion.
            game.show_campaign_map();
            HandlerAction::Proceed
        }
        SherwoodConfirmationAction::StartMission {
            men_to_blazon: true,
        } => {
            dispatch_local_command(
                &host.transport,
                &mut frame.stage_commands(),
                &PlayerCommand::UnselectAllPcs,
            );
            dispatch_local_command(
                &host.transport,
                &mut frame.stage_commands(),
                &PlayerCommand::CampaignConvertSelectedPeasantsToBlazons,
            );
            game.persistent.campaign_map_active = true;
            game.persistent.campaign_map_displayed = true;
            game.set_men_to_blazon_conversion(false);
            dispatch_local_command(
                &host.transport,
                &mut frame.stage_commands(),
                &PlayerCommand::SetMenToBlazonConversionMode { on: false },
            );
            HandlerAction::Proceed
        }
        SherwoodConfirmationAction::StartMission {
            men_to_blazon: false,
        } => {
            let mission_id = mission_id();
            dispatch_local_command(
                &host.transport,
                &mut frame.stage_commands(),
                &PlayerCommand::CampaignHarvestProductionSectorState,
            );
            if defer_multiplayer_campaign_exit(host, mission_id) {
                return HandlerAction::Proceed;
            }
            callbacks.queue_operation(SaveLoadRequest::Sherwood { mission_id });
            HandlerAction::Exit(GameCode::LevelInterrupted)
        }
    }
}

/// Record the host's committed Sherwood choice where that choice is
/// dispatched, so the event is durable evidence of the command rather than of
/// a click. A peer's campaign command is refused by transport authority, and a
/// command that failed to reach the worker was never committed, so neither
/// publishes an event. The emission itself lives in one shared helper,
/// alongside the `POST /command` commit site.
fn record_campaign_choice(host: &Host, mission_index: usize, dispatched: Result<(), String>) {
    if dispatched.is_err()
        || (host.transport.net().is_some()
            && host.transport.local_seat() != engine_player_command::PlayerId::HOST)
    {
        return;
    }
    crate::observability::campaign_choice(mission_index, host.transport.local_seat());
}

/// Authoritative side effects of a completed Sherwood mission-description
/// modal. Extracted beside the confirmation dispatch so every `MissionChoice`
/// can be driven and asserted without a renderer.
fn dispatch_sherwood_mission_choice(
    choice: MissionChoice,
    mission_index: usize,
    men_to_blazon: bool,
    game: &mut Game,
    host: &Host,
    frame: &mut MissionFrame,
    enable: &mut SherwoodButtonEnable,
) {
    match choice {
        MissionChoice::StartMission => {
            let dispatched = try_dispatch_local_command(
                &host.transport,
                &mut frame.stage_commands(),
                &PlayerCommand::CampaignSelectNextMission {
                    mission_idx: Some(mission_index),
                },
            );
            record_campaign_choice(host, mission_index, dispatched);
            game.set_men_to_blazon_conversion(men_to_blazon);
            dispatch_local_command(
                &host.transport,
                &mut frame.stage_commands(),
                &PlayerCommand::SetMenToBlazonConversionMode { on: men_to_blazon },
            );
            // Selecting the mission on the HUD is the interaction itself: the
            // script answers startup message 1000 by walking the selection
            // across the log to the deployment zone. Without it the click only
            // highlights the element and the men stay on the near side. The
            // blazon-conversion choice starts no mission, so it sends nobody.
            if !men_to_blazon {
                dispatch_local_command(
                    &host.transport,
                    &mut frame.stage_commands(),
                    &PlayerCommand::DispatchStartupMessage {
                        msg: GO_TO_EXIT_STARTUP_MESSAGE,
                        arg1: 0,
                        arg2: 0,
                    },
                );
            }
            *enable = SherwoodButtonEnable::post_commit();
        }
        MissionChoice::ShowPendingMissions => {
            dispatch_local_command(
                &host.transport,
                &mut frame.stage_commands(),
                &PlayerCommand::CampaignSwapPendingToAccessibleMissions,
            );
            game.show_campaign_map();
        }
        MissionChoice::None => game.show_campaign_map(),
    }
    game.persistent.campaign_map_displayed = false;
}

impl SherwoodCtx<'_> {
    /// Advance one non-map Sherwood modal flow (pseudo-mission debriefing,
    /// mission description, or a Yes/No confirmation) by a presentation frame.
    ///
    /// Every path returns the frame's handler decision; a still-pending modal
    /// re-arms itself in `flow` first.
    fn drive_sherwood_modal_flow(
        &mut self,
        active_flow: SherwoodCampaignFlow,
        frame: &mut MissionFrame,
        modal: &mut SherwoodModalResources<'_>,
    ) -> Result<HandlerAction, super::MissionError> {
        let game = &mut *self.game;
        let engine = &mut *self.engine;
        let host = &mut *self.host;
        let callbacks = &mut *self.callbacks;
        let assets = self.assets;
        let portrait_cache = self.portrait_cache;
        let event_pump = &mut *self.window;
        let renderer = &mut *self.renderer;
        let menu_resources = &mut *self.menu_resources;
        let sherwood_flow = &mut *self.flow;
        let sherwood_enable = &mut *self.enable;
        let cursor_res = &mut *modal.cursor_res;
        let cursor_renderer = &mut *modal.cursor_renderer;
        {
            match active_flow {
                SherwoodCampaignFlow::Map(_) => {
                    unreachable!("the overlay shell re-arms the campaign-map flow itself")
                }
                SherwoodCampaignFlow::PseudoDebrief { mut state } => {
                    let outcome = if let Some(resources) = menu_resources.as_ref() {
                        let cursor =
                            Some(default_modal_cursor(cursor_renderer, cursor_res, renderer));
                        state.tick(&mut ModalScreenIo {
                            window: event_pump,
                            renderer,
                            resources,
                            cursor: cursor.as_ref(),
                        })
                    } else {
                        tracing::warn!(
                            "Pseudo-mission debriefing resources disappeared — acknowledging it"
                        );
                        Some(ingame_menu::DebriefingOutcome::Ok)
                    };
                    if outcome.is_none() {
                        *sherwood_flow = Some(SherwoodCampaignFlow::PseudoDebrief { state });
                        return Ok(HandlerAction::Proceed);
                    }

                    let action = engine_api::ExternalAction::AcknowledgePseudoMissionDebrief;
                    let result = mission_description::admit_paused_campaign_action(
                        engine,
                        assets,
                        action.clone(),
                    );
                    assert!(matches!(
                        result,
                        engine_api::ExternalActionResult::AcknowledgePseudoMissionDebrief
                    ));
                    frame.record_applied_external_action(action);
                    // The acknowledgement resets hashed campaign state; the
                    // peer never runs this overlay, so the same reset must
                    // ride the replicated stream or the seats desync at the
                    // next hash boundary (H39 frame 1900). The synchronous
                    // admission above already applied it locally for the
                    // modal result; every seat re-applies the replicated
                    // copy at its target frame (idempotent reset).
                    dispatch_local_command(
                        &host.transport,
                        &mut frame.stage_commands(),
                        &PlayerCommand::AcknowledgePseudoMissionDebrief,
                    );
                    if engine.campaign().get_ares() == 0 {
                        return Ok(HandlerAction::Exit(GameCode::Quit));
                    }
                    game.show_campaign_map();
                    Ok(HandlerAction::Proceed)
                }
                SherwoodCampaignFlow::MissionDescription {
                    mission_index,
                    mut state,
                    mut admitted_actions,
                } => {
                    let Some(resources) = menu_resources.as_mut() else {
                        panic!("mission-description resources disappeared while the modal was open")
                    };
                    let cursor = default_modal_cursor(cursor_renderer, cursor_res, renderer);
                    let mut frame_actions = Vec::new();
                    let outcome = state.tick(
                        &mut ModalScreenIo {
                            window: event_pump,
                            renderer,
                            resources,
                            cursor: Some(&cursor),
                        },
                        engine,
                        assets,
                        &mut frame_actions,
                        &assets.profile_manager,
                    );
                    admitted_actions.extend(frame_actions);
                    let Some((choice, men_to_blazon)) = outcome else {
                        *sherwood_flow = Some(SherwoodCampaignFlow::MissionDescription {
                            mission_index,
                            state,
                            admitted_actions,
                        });
                        return Ok(HandlerAction::Proceed);
                    };
                    for action in admitted_actions {
                        frame.record_applied_external_action(action);
                    }
                    dispatch_sherwood_mission_choice(
                        choice,
                        mission_index,
                        men_to_blazon,
                        game,
                        host,
                        frame,
                        sherwood_enable,
                    );
                    Ok(HandlerAction::Proceed)
                }
                SherwoodCampaignFlow::Confirmation { mut state, action } => {
                    let resources =
                        required_menu_resources(menu_resources, "Sherwood mission confirmation");
                    let cursor = default_modal_cursor(cursor_renderer, cursor_res, renderer);
                    let Some(confirmed) = state.tick(&mut ModalScreenIo {
                        window: event_pump,
                        renderer,
                        resources,
                        cursor: Some(&cursor),
                    }) else {
                        *sherwood_flow = Some(SherwoodCampaignFlow::Confirmation { state, action });
                        return Ok(HandlerAction::Proceed);
                    };
                    if !confirmed {
                        return Ok(HandlerAction::Proceed);
                    }
                    Ok(dispatch_sherwood_confirmation(
                        action,
                        || current_mission_id(engine.campaign(), &assets.profile_manager),
                        game,
                        host,
                        frame,
                        callbacks,
                    ))
                }
                SherwoodCampaignFlow::PerksPanel { mut state } => {
                    if !game.is_sherwood {
                        // The panel is Sherwood-only.  A flow that somehow
                        // outlives the camp is dropped rather than drawn over
                        // another mission.
                        return Ok(HandlerAction::Proceed);
                    }
                    let Some(resources) = menu_resources.as_ref() else {
                        tracing::warn!("Sherwood perks: menu resources unavailable — closing");
                        return Ok(HandlerAction::Proceed);
                    };
                    let campaign = engine.campaign();
                    let (rows, clovers) = ingame_menu::campaign_rows(
                        campaign,
                        &assets.profile_manager,
                        portrait_cache,
                        &resources.menu_text,
                    );
                    state.set_rows(rows, clovers);
                    let cursor = default_modal_cursor(cursor_renderer, cursor_res, renderer);
                    let outcome = state.tick(&mut ModalScreenIo {
                        window: event_pump,
                        renderer,
                        resources,
                        cursor: Some(&cursor),
                    });
                    match outcome {
                        None => {
                            *sherwood_flow = Some(SherwoodCampaignFlow::PerksPanel { state });
                            Ok(HandlerAction::Proceed)
                        }
                        Some(ingame_menu::PerksPanelOutcome::Close) => Ok(HandlerAction::Proceed),
                        Some(outcome) => {
                            if let Some(command) = outcome.player_command() {
                                dispatch_local_command(
                                    &host.transport,
                                    &mut frame.stage_commands(),
                                    &command,
                                );
                            }
                            *sherwood_flow = Some(SherwoodCampaignFlow::PerksPanel { state });
                            Ok(HandlerAction::Proceed)
                        }
                    }
                }
            }
        }
    }
}

/// Whether the Sherwood overlay entrance admits this seat to drive a modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SherwoodOverlayEntrance {
    /// The seat was admitted; the renderer-bound body follows this call.
    Allowed,
    /// A non-host seat was refused, the message was published and `on_allowed`
    /// was never invoked. The caller returns `Proceed` immediately.
    Refused,
}

/// Gate the Sherwood overlay against non-host seats and publish the refusal.
///
/// `on_allowed` stands for everything the handler does after the gate. A
/// refused client never reaches it, so no command or save request can enter
/// `frame`/`callbacks`. The handler passes a no-op because its body follows
/// the gate; the test passes a command-staging stand-in, which makes the
/// "nothing reached the frame/callbacks" assertion falsifiable.
fn run_sherwood_overlay_entrance<P>(
    game: &mut Game,
    host: &Host,
    campaign_map_active: bool,
    flow_is_some: bool,
    frame: &mut MissionFrame,
    callbacks: &mut RustCallbacks,
    on_allowed: P,
) -> SherwoodOverlayEntrance
where
    P: FnOnce(&mut MissionFrame, &mut RustCallbacks),
{
    if host.transport.net().is_some()
        && host.transport.local_seat() != engine_player_command::PlayerId::HOST
        && (campaign_map_active || flow_is_some)
    {
        // Mission-description ticks can spend blazons through synchronous
        // external actions, so clients must not even advance their local
        // campaign modal state. They keep simulating until the host publishes
        // the exact campaign-exit snapshot.
        game.display_message(
            "The multiplayer host is choosing the next campaign action.".to_string(),
            100,
        );
        return SherwoodOverlayEntrance::Refused;
    }
    on_allowed(frame, callbacks);
    SherwoodOverlayEntrance::Allowed
}

/// Shared bookkeeping result of a completed campaign-map modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CampaignMapExit {
    /// A reshow is pending: keep the map active, skip the choice dispatch and
    /// re-enter the overlay next frame.
    reenter: bool,
    /// A reshow was observed outside the modal's own poll (legacy path), so
    /// the overlay's displayed flag survives the close.
    redisplay_requested: bool,
}

/// Apply the shared pre-dispatch bookkeeping of a completed campaign map.
///
/// Extracted from `handle_sherwood_campaign_map_overlay` so the redisplay
/// re-entry decision can be driven without a renderer. `on_dispatch` stands
/// for the command/save-bound `match choice` that follows this call; the
/// handler passes a no-op because its dispatch continues directly. The test
/// passes a command-staging stand-in, which makes "no mission launched on a
/// redisplay" falsifiable.
fn run_campaign_map_exit<P>(
    choice: CampaignMapChoice,
    game: &mut Game,
    on_dispatch: P,
) -> CampaignMapExit
where
    P: FnOnce(),
{
    if choice == CampaignMapChoice::Redisplay
        && game.operation.get_current() == GameCode::LevelInProgress
    {
        return CampaignMapExit {
            reenter: true,
            redisplay_requested: false,
        };
    }
    if choice == CampaignMapChoice::Redisplay {
        game.persistent.campaign_map_active = false;
    }
    let redisplay_requested = game.take_campaign_map_redisplay()
        && game.operation.get_current() == GameCode::LevelInProgress;
    if !redisplay_requested {
        game.persistent.campaign_map_active = false;
    }
    on_dispatch();
    CampaignMapExit {
        reenter: false,
        redisplay_requested,
    }
}

/// How the overlay handles a mission selected on the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MapSelectionExit<D, C> {
    /// The description modal is open; no mission has been committed yet.
    Description(D),
    /// Menu resources are gone, so the legacy direct-commit path runs.
    Commit(C),
}

/// Choose between opening the mission-description modal and the legacy direct
/// commit when menu resources are unavailable. Extracted from the
/// `SelectMission` arm of `handle_sherwood_campaign_map_overlay` so "selection
/// alone commits nothing" can be driven in a GPU-free test. The closures stand
/// for the renderer-bound modal construction and the command dispatch; the
/// handler supplies the real ones and returns `Proceed` when the description
/// opens.
fn open_map_selection<D, C>(
    has_menu_resources: bool,
    on_description: impl FnOnce() -> D,
    on_commit: impl FnOnce() -> C,
) -> MapSelectionExit<D, C> {
    if has_menu_resources {
        MapSelectionExit::Description(on_description())
    } else {
        MapSelectionExit::Commit(on_commit())
    }
}

/// Handle the Sherwood campaign-map overlay modal.
///
/// Returns `HandlerAction::Exit(GameCode::Quit)` when the player
/// escapes out of the map (emergency quit-game path).  Returns
/// `Proceed` otherwise.
pub(super) fn handle_sherwood_campaign_map_overlay(
    mut ctx: SherwoodCtx<'_>,
    frame: &mut MissionFrame,
    mut modal: SherwoodModalResources<'_>,
) -> Result<HandlerAction, super::MissionError> {
    let campaign_map_active = ctx.game.persistent.campaign_map_active;
    let flow_is_some = ctx.flow.is_some();
    if run_sherwood_overlay_entrance(
        ctx.game,
        ctx.host,
        campaign_map_active,
        flow_is_some,
        frame,
        ctx.callbacks,
        |_, _| {},
    ) == SherwoodOverlayEntrance::Refused
    {
        return Ok(HandlerAction::Proceed);
    }
    if let Some(active_flow) = ctx.flow.take() {
        match active_flow {
            SherwoodCampaignFlow::Map(state) => {
                *ctx.flow = Some(SherwoodCampaignFlow::Map(state));
            }
            other => return ctx.drive_sherwood_modal_flow(other, frame, &mut modal),
        }
    }
    let game = &mut *ctx.game;
    let engine = &mut *ctx.engine;
    let host = &mut *ctx.host;
    let assets = ctx.assets;
    let event_pump = &mut *ctx.window;
    let renderer = &mut *ctx.renderer;
    let menu_resources = &mut *ctx.menu_resources;
    let sherwood_flow = &mut *ctx.flow;
    let sherwood_enable = &mut *ctx.enable;
    let cursor_res = &mut *modal.cursor_res;
    let cursor_renderer = &mut *modal.cursor_renderer;
    let text_res = &mut *modal.text_res;
    let sherwood_campaign_map = &mut *modal.campaign_map;
    // ── Sherwood campaign-map overlay ──
    // Open the campaign-map overlay whenever `campaign_map_active`
    // is set (player entered Sherwood, or the DisplayCampaignMap
    // widget fired). The persistent modal below advances exactly one
    // presentation frame per outer mission iteration.
    if game.persistent.campaign_map_active {
        // The `campaign_map_displayed` flag flips here, once the
        // overlay is actually about to open — NOT
        // in `ShowCampaignMap` the way the pre-refactor Rust code did.
        // The split keeps the save/load invariant: a save taken in the
        // "requested but not yet opened" window reloads without the
        // overlay flagged as displayed.
        // Pseudo-mission debriefing is triggered from inside the map
        // modal after its 500 ms timer.
        let pseudo_status = engine.campaign().get_last_pseudo_mission_status();
        let pseudo_debrief_pending = pseudo_status != engine_mission::MissionStatus::Available;
        if sherwood_flow.is_none() {
            let (campaign_view_config, campaign_history) = host
                .application_context()
                .with_active_profile(|profile| {
                    (profile.gameplay_config, profile.campaign_history.clone())
                })
                .unwrap_or_else(|error| {
                    panic!("campaign presentation requires an active profile: {error}")
                });
            game.mark_campaign_map_displayed();
            game.take_campaign_map_redisplay();
            let campaign = engine.campaign();
            sherwood_campaign_map.update_all(campaign, &assets.profile_manager);
            let default_menu_text = resources::MenuText::default();
            let menu_text: &dyn engine_sherwood_stat::MenuTextLookup = match menu_resources.as_ref()
            {
                Some(resources) => &resources.menu_text,
                None => &default_menu_text,
            };
            sherwood_campaign_map.update_war_crime_text(campaign, menu_text);
            *sherwood_flow = Some(SherwoodCampaignFlow::Map(
                campaign_map::CampaignMapModalState::new(
                    host.application_context(),
                    renderer,
                    campaign,
                    &assets.profile_manager,
                    sherwood_campaign_map,
                    menu_resources.as_mut(),
                    text_res,
                    host.frontend.resources.shipping.as_deref(),
                    pseudo_debrief_pending,
                    campaign_view_config.campaign_presentation,
                    campaign_view_config.show_achievement_badges,
                    &campaign_history,
                ),
            ));
        }

        let cursor = Some(default_modal_cursor(cursor_renderer, cursor_res, renderer));
        let choice = match sherwood_flow.as_mut() {
            Some(SherwoodCampaignFlow::Map(state)) => state.tick(
                event_pump,
                renderer,
                game,
                engine.campaign(),
                &assets.profile_manager,
                menu_resources.as_ref(),
                cursor,
            ),
            Some(_) => unreachable!("non-map Sherwood flow reached campaign-map driver"),
            None => unreachable!("campaign-map state was not initialized"),
        };
        let Some(choice) = choice else {
            return Ok(HandlerAction::Proceed);
        };
        *sherwood_flow = None;

        // Leave `campaign_map_active` set and return `Proceed` on a reshow so
        // the next frame re-enters this handler and rebuilds the map at the
        // new resolution. The choice dispatch below must not run on that path.
        // A reshow observed outside the modal's own poll is handled by the
        // same bookkeeping and keeps the overlay's displayed flag.
        let CampaignMapExit {
            reenter,
            redisplay_requested,
        } = run_campaign_map_exit(choice, game, || {});
        if reenter {
            return Ok(HandlerAction::Proceed);
        }
        // Defer clearing `campaign_map_displayed` until we know the
        // match arm below didn't take the Quit (emergency-end)
        // branch.  The Quit branch preserves the flag so a save-on-
        // emergency-exit restores the overlay.  Clear eagerly for
        // the non-Quit path; the Quit arm early-returns before we'd
        // reach that clear.
        match choice {
            CampaignMapChoice::PseudoDebriefTimer => {
                return ctx.on_pseudo_debrief_timer(frame, &mut modal, pseudo_status);
            }
            CampaignMapChoice::SelectMission(idx) => {
                // Open the pre-mission description dialog: clicking a
                // location does *not* commit the mission on its own;
                // it pops the mission-description modal first and only
                // commits on `StartMission`.  On
                // `ShowPendingMissions` the accessible list is rebuilt
                // from the pending list; otherwise the campaign map
                // is re-shown.
                let has_menu_resources = menu_resources.is_some();
                match open_map_selection(
                    has_menu_resources,
                    || {
                        let resources = menu_resources
                            .as_mut()
                            .expect("description branch requires menu resources");
                        let mission_descriptors = {
                            let campaign = engine.campaign();
                            let mission = &campaign.missions[idx];
                            let mission_id = mission.profile(&assets.profile_manager).id;
                            crate::mission_descriptors::for_presentation(
                                host.application_context(),
                                host.frontend.resources.shipping.as_deref(),
                                mission_id,
                            )
                        };
                        *sherwood_flow = Some(SherwoodCampaignFlow::MissionDescription {
                            mission_index: idx,
                            state: mission_description::MissionDescriptionModalState::new(
                                event_pump,
                                renderer,
                                resources,
                                idx,
                                engine,
                                &assets.profile_manager,
                                mission_descriptors.as_ref(),
                                text_res,
                            ),
                            admitted_actions: Vec::new(),
                        });
                    },
                    || {
                        tracing::warn!(
                            "menu_resources unavailable — skipping mission description dialog \
                             and auto-committing mission {idx}"
                        );
                        let dispatched = try_dispatch_local_command(
                            &host.transport,
                            &mut frame.stage_commands(),
                            &PlayerCommand::CampaignSelectNextMission {
                                mission_idx: Some(idx),
                            },
                        );
                        record_campaign_choice(host, idx, dispatched);
                        *sherwood_enable = SherwoodButtonEnable::post_commit();
                    },
                ) {
                    MapSelectionExit::Description(()) => return Ok(HandlerAction::Proceed),
                    MapSelectionExit::Commit(()) => {}
                }
            }
            CampaignMapChoice::Quit => {
                if ctx.engine.campaign().next_mission_idx.is_some() {
                    // A mission is committed: the map is a detour from
                    // Sherwood, so Escape returns to the camp with the commit
                    // standing instead of ending the session.
                    game.persistent.campaign_map_active = false;
                    game.persistent.campaign_map_displayed = false;
                    return Ok(HandlerAction::Continue);
                }
                // Escape / window close from the overlay with no
                // mission committed: exit Sherwood to the main menu.
                // We deliberately leave `campaign_map_displayed` set
                // so a save-on-exit would restore the overlay.
                return Ok(HandlerAction::Exit(GameCode::Quit));
            }
            CampaignMapChoice::Redisplay => {
                // Reached only when a redisplay was requested but
                // `game.operation` was no longer LevelInProgress (the
                // LevelInProgress arm took the `return Ok(Proceed)`
                // path above).  Fall through to the tail cleanup.
            }
        }

        // Non-Quit tail: clear `campaign_map_displayed` (the Quit
        // arm above early-returned so we only hit this on the
        // non-emergency-exit path). Information bars are immediate-mode and
        // read campaign state directly; there is no Engine mutation to queue.
        if !redisplay_requested {
            game.persistent.campaign_map_displayed = false;
        }
    }

    Ok(HandlerAction::Proceed)
}

impl SherwoodCtx<'_> {
    /// The campaign map's pseudo-mission debriefing timer fired: open the
    /// win/lose debriefing modal, or acknowledge it directly when the menu
    /// resources are unavailable.
    fn on_pseudo_debrief_timer(
        &mut self,
        frame: &mut MissionFrame,
        modal: &mut SherwoodModalResources<'_>,
        pseudo_status: engine_mission::MissionStatus,
    ) -> Result<HandlerAction, super::MissionError> {
        let game = &mut *self.game;
        let engine = &mut *self.engine;
        let host = &mut *self.host;
        let assets = self.assets;
        let menu_resources = &mut *self.menu_resources;
        let sherwood_flow = &mut *self.flow;
        let text_res = &mut *modal.text_res;
        {
            {
                {
                    let won = pseudo_status == engine_mission::MissionStatus::Won;
                    if let Some(resources) = menu_resources.as_ref() {
                        // Try the per-mission win/lose text first, fall
                        // back to the generic strategical-mission text
                        // only if the resource lookup fails.
                        let last_id = engine.campaign().last_pseudo_mission_id;
                        let pseudo_red = crate::mission_descriptors::for_presentation(
                            host.application_context(),
                            host.frontend.resources.shipping.as_deref(),
                            last_id,
                        );
                        let per_mission_text = pseudo_red.as_ref().and_then(|desc| {
                        let table_id = if won {
                            desc.debriefing.win_text_table_id
                        } else {
                            desc.debriefing.lose_text_table_id
                        };
                        if !text_res.has_resource(table_id) {
                            return None;
                        }
                        match text_res.get_string(table_id, 0) {
                            Ok(s) => Some(s.to_string()),
                            Err(e) => {
                                tracing::warn!(
                                    "Pseudo-mission debriefing: text {table_id}/0 not found: {e}"
                                );
                                None
                            }
                        }
                    });
                        let text = per_mission_text.unwrap_or_else(|| {
                            let id = if won {
                                resources::MT_MSG_STRATEGICAL_MISSION_WON
                            } else {
                                resources::MT_MSG_STRATEGICAL_MISSION_LOST
                            };
                            resources.menu_text.get(id)
                        });
                        *sherwood_flow = Some(SherwoodCampaignFlow::PseudoDebrief {
                            state: ingame_menu::DebriefingModalState::new(
                                resources,
                                ingame_menu::DebriefingContent {
                                    body: text,
                                    end: ingame_menu::MissionEndKind::from_won(won),
                                    ..Default::default()
                                },
                            ),
                        });
                        return Ok(HandlerAction::Proceed);
                    } else {
                        tracing::warn!(
                            "Pseudo-mission debriefing: menu resources unavailable — dropping dialog"
                        );
                    }
                    let action = engine_api::ExternalAction::AcknowledgePseudoMissionDebrief;
                    let result = mission_description::admit_paused_campaign_action(
                        engine,
                        assets,
                        action.clone(),
                    );
                    assert!(matches!(
                        result,
                        engine_api::ExternalActionResult::AcknowledgePseudoMissionDebrief
                    ));
                    frame.record_applied_external_action(action);
                    // Replicate the hashed-state reset to every seat (see
                    // the PseudoDebrief flow): the peer has no overlay and
                    // would otherwise keep the stale pseudo status.
                    dispatch_local_command(
                        &host.transport,
                        &mut frame.stage_commands(),
                        &PlayerCommand::AcknowledgePseudoMissionDebrief,
                    );
                    let ares_after = engine.campaign().get_ares();
                    if ares_after == 0 {
                        return Ok(HandlerAction::Exit(GameCode::Quit));
                    }
                    game.show_campaign_map();
                    Ok(HandlerAction::Proceed)
                }
            }
        }
    }
}

#[cfg(test)]
mod shift_planning_tests {
    use super::*;

    #[test]
    fn fighting_players_can_select_another_portrait_without_starting_a_gesture() {
        use crate::host::test_support::{add_pc_with_status, fixture};
        use robin_engine::engine::SimulationFrameInput;
        use robin_engine::player_command::{PlayerId, PlayerInput};

        let (mut engine, assets, mut host) = fixture();
        let teammate = add_pc_with_status(&mut engine, 50.0, 50.0, Posture::Upright, true, 100);
        let mut fighter = engine.get_entity(teammate).unwrap().clone();
        if let engine_element::Entity::Pc(pc) = &mut fighter {
            pc.human.opponents = vec![teammate].into();
        } else {
            panic!("fixture must contain a PC");
        }
        let fighter = engine.test_add_entity(fighter);
        engine
            .advance_frame(
                &assets,
                SimulationFrameInput::new(vec![
                    PlayerCommand::ConnectSeat {
                        player_id: PlayerId(1),
                        nickname: "Client".into(),
                    }
                    .into(),
                ])
                .with_hourglass(false),
            )
            .unwrap();
        let cache = PortraitCache::new();
        for seat in [PlayerId::HOST, PlayerId(1)] {
            engine
                .advance_frame(
                    &assets,
                    SimulationFrameInput::new(vec![
                        PlayerInput::new(
                            seat,
                            PlayerCommand::SelectPc {
                                pc_id: fighter,
                                append: false,
                            },
                        )
                        .into(),
                    ])
                    .with_hourglass(false),
                )
                .unwrap();
            let (net, _incoming, outgoing, _, _) = crate::multiplayer::NetChannels::new();
            host.transport = crate::host::HostTransport::test_session(net, seat);
            assert!(crate::game_input::is_selected_unit_swordfighting(
                &engine.presentation_view(),
                seat
            ));
            let x = i32::from(ui_panel::slot_left_x(800, 0, 5)) + 50;
            let y = 550;
            let hit = ui_panel::hit_test_portrait_detailed(
                &engine.presentation_view(),
                seat,
                &cache,
                800,
                600,
                x as f32,
                y as f32,
            )
            .unwrap();
            assert_eq!(hit.pc_id, teammate);
            for (clicks, move_pointer) in [(1, false), (1, true), (2, true)] {
                let mut commands = FrameCommands::new();
                let mut ctx = MouseCtx {
                    engine: &engine,
                    host: &mut host,
                    assets: &assets,
                    portrait_cache: &cache,
                    frame_cmds: &mut commands,
                    screen_width: 800,
                    screen_height: 600,
                    modifiers: InputModifiers {
                        ctrl: false,
                        shift: false,
                        alt: false,
                        plan: false,
                    },
                };
                ctx.on_left_mouse_down(x, y, clicks);
                assert!(ctx.host.frontend.input.left_mouse_down());
                assert!(!ctx.host.frontend.input.is_dragging());
                if move_pointer {
                    ctx.on_mouse_move(x + 1, y);
                }
                assert!(ctx.host.frontend.mouse_way().is_empty());
                ctx.on_left_mouse_up(x, y);
                assert!(
                    commands.is_empty(),
                    "network commands must await the host echo"
                );
                let sent = outgoing.try_iter().collect::<Vec<_>>();
                assert!(
                    sent.iter().any(|message| matches!(
                        message,
                        crate::multiplayer::NetOutbound::Input {
                            command: PlayerCommand::SelectPc { pc_id, .. }, ..
                        } if *pc_id == teammate
                    )),
                    "seat={seat:?}, clicks={clicks}, movement={move_pointer}: {sent:?}"
                );
                assert!(!sent.iter().any(|message| matches!(
                    message,
                    crate::multiplayer::NetOutbound::Input {
                        command: PlayerCommand::SwordStrikeCmd { .. }
                            | PlayerCommand::EnterSwordfight { .. }
                            | PlayerCommand::BoxSelect { .. },
                        ..
                    }
                )));
            }
        }
    }

    #[test]
    fn touch_takeover_cancels_gesture_without_dispatching_world_release() {
        let mut host = Host::scratch(640.0, 480.0);
        host.frontend
            .input
            .press_left_pointer(Default::default(), 2);
        host.frontend
            .input
            .start_multi_selection(Default::default());
        host.frontend.input.latch_selection_outline();
        host.frontend.input.ignore_mouse_event(true, true, true);
        let mut commands = FrameCommands::new();

        cancel_left_pointer(&mut host, &mut commands);

        assert!(
            commands.is_empty(),
            "touch takeover cannot box-select or click the world"
        );
        assert!(!host.frontend.input.left_mouse_down());
        assert!(!host.frontend.input.is_dragging());
        assert!(!host.frontend.input.multi_selection_active());
        assert!(!host.frontend.input.draw_multi_selection());
        assert!(!host.frontend.input.ignore_next_drag());
        assert!(!host.frontend.input.consume_suppressed_click());
        assert!(!host.frontend.input.release_left_pointer());
        host.frontend
            .input
            .press_left_pointer(Default::default(), 2);
        assert!(host.frontend.input.release_left_pointer());
    }

    #[test]
    fn touch_right_cancel_dispatches_no_release_or_click_command() {
        use crate::host::test_support::fixture;

        let (engine, assets, mut host) = fixture();
        host.frontend
            .input
            .press_left_pointer(Default::default(), 2);
        host.frontend.begin_right_pointer(2);
        host.frontend
            .input
            .start_multi_selection(engine_coordinates::MapPoint::new(1.0, 2.0));
        host.frontend
            .input
            .start_multi_unselection(engine_coordinates::MapPoint::new(3.0, 4.0));
        host.frontend.input.latch_selection_outline();
        assert!(
            host.frontend
                .route_hud_event(&GameEvent::MouseDown(10, 10, 3, 2), true)
        );
        let mut commands = FrameCommands::new();
        let cache = PortraitCache::new();

        handle_mouse_input(
            MouseCtx {
                engine: &engine,
                host: &mut host,
                assets: &assets,
                portrait_cache: &cache,
                frame_cmds: &mut commands,
                screen_width: 800,
                screen_height: 600,
                modifiers: InputModifiers {
                    ctrl: false,
                    shift: false,
                    alt: false,
                    plan: false,
                },
            },
            &[GameEvent::TouchDragCancelled { button: 3 }],
            None,
            false,
        );

        assert!(
            commands.is_empty(),
            "touch cancellation cannot dispatch a release"
        );
        assert!(host.frontend.input.left_mouse_down());
        assert!(!host.frontend.input.controls.right_mouse_down);
        assert!(host.frontend.input.multi_selection_active());
        assert!(!host.frontend.input.multi_unselection_active());
        assert!(!host.frontend.input.draw_multi_selection());
        assert!(
            !host
                .frontend
                .route_hud_event(&GameEvent::MouseUp(10, 10, 3), false)
        );
        assert!(!host.frontend.release_right_pointer());
        assert!(host.frontend.release_left_pointer());
    }

    #[test]
    fn hypothetical_action_can_be_selected_when_live_ammo_disables_it() {
        assert!(portrait_action_dispatchable(true, Action::Bow, false));
        assert!(!portrait_action_dispatchable(false, Action::Bow, false));
        assert!(!portrait_action_dispatchable(true, Action::NoAction, false));
    }

    #[test]
    fn right_click_on_selected_action_only_cancels_it() {
        assert_eq!(
            portrait_action_right_click(Action::Bow, Action::Bow, 15, false),
            PortraitActionRightClick::Cancel
        );
    }

    #[test]
    fn right_click_on_unselected_ammo_action_drops_one_without_shift() {
        assert_eq!(
            portrait_action_right_click(Action::Bow, Action::NoAction, 15, false),
            PortraitActionRightClick::DropAmmo(1)
        );
    }

    #[test]
    fn repeated_right_click_on_unselected_ammo_action_drops_several() {
        assert_eq!(
            portrait_action_right_click(Action::Bow, Action::NoAction, 15, true),
            PortraitActionRightClick::DropAmmo(5)
        );
    }

    #[test]
    fn right_click_on_unselected_unlimited_action_still_cancels() {
        assert_eq!(
            portrait_action_right_click(Action::Hit, Action::NoAction, 0, true),
            PortraitActionRightClick::Cancel
        );
    }
}

/// Snapshot the three live gates shared by every player-facing route into the
/// Sherwood trading panel. The authoritative command repeats these checks.
pub(super) fn sherwood_trading_access(
    host: &Host,
    engine: &Engine,
    profiles: &engine_profiles::ProfileManager,
) -> crate::host::SherwoodTradingAccess {
    crate::host::SherwoodTradingAccess {
        local_is_host: host.transport.local_seat() == engine_player_command::PlayerId::HOST,
        enabled: engine.sim_config().sherwood_trading,
        in_sherwood: engine.is_sherwood(profiles),
    }
}

pub(super) fn request_sherwood_trading_panel(
    host: &mut Host,
    engine: &Engine,
    profiles: &engine_profiles::ProfileManager,
) -> Result<(), robin_engine::trading::TradeRejectReason> {
    let access = sherwood_trading_access(host, engine, profiles);
    host.effects.request_sherwood_trading(access)
}

pub(super) fn center_on_reselected_portrait_pc(
    host: &mut Host,
    engine: &Engine,
    local_seat: engine_player_command::PlayerId,
    pc_id: engine_element::EntityId,
    append: bool,
    area: PortraitHitArea,
) -> bool {
    if append
        || !matches!(
            area,
            PortraitHitArea::TopScroll | PortraitHitArea::BottomScroll | PortraitHitArea::Visage
        )
        || !engine.hero_selection(local_seat).contains(&pc_id)
    {
        return false;
    }

    let Some(entity) = engine.get_entity(pc_id) else {
        tracing::warn!("Portrait reselect: selected PC {:?} is missing", pc_id);
        return false;
    };

    // Selecting an already-selected portrait is rewritten into a
    // `MSG_CENTER_ON` before the normal `MSG_SELECT_CHARACTER_WITH_ECHO`
    // flow continues.
    host.frontend
        .viewport
        .center_on_point(entity.position_iface().map_position());
    true
}

pub(super) fn allied_portrait_center(
    engine: &Engine,
    members: &[engine_element::EntityId],
) -> Option<robin_engine::coordinates::MapPoint> {
    let mut count = 0_u32;
    let mut sum_x = 0.0_f32;
    let mut sum_y = 0.0_f32;
    for member in members {
        let Some(entity) = engine.get_entity(*member) else {
            tracing::warn!(?member, "Allied portrait center: group member is missing");
            continue;
        };
        let point = entity.position_iface().map_position();
        count += 1;
        sum_x += point.x;
        sum_y += point.y;
    }
    (count > 0).then(|| {
        let reciprocal = 1.0 / count as f32;
        robin_engine::coordinates::MapPoint::new(sum_x * reciprocal, sum_y * reciprocal)
    })
}

pub(super) fn center_on_reselected_allied_portrait(
    host: &mut Host,
    engine: &Engine,
    local_seat: engine_player_command::PlayerId,
    members: &[engine_element::EntityId],
    append: bool,
    area: PortraitHitArea,
) -> bool {
    if append
        || !matches!(
            area,
            PortraitHitArea::TopScroll | PortraitHitArea::BottomScroll | PortraitHitArea::Visage
        )
        || engine.tactical_selection(local_seat) != members
    {
        return false;
    }

    let Some(center) = allied_portrait_center(engine, members) else {
        tracing::warn!("Allied portrait reselect: group has no live members");
        return false;
    };
    host.frontend.viewport.center_on_point(center);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sherwood_hud::SherwoodButtonSprites;
    use robin_engine::element::EntityIdKind;

    fn pc(index: u32) -> engine_element::EntityId {
        engine_element::EntityId::new(index, EntityIdKind::Pc)
    }

    /// The Sherwood rail with a committed mission and two selected recruits.
    fn post_commit_rail() -> (SherwoodHudLayout, SherwoodButtonEnable) {
        let layout = SherwoodHudLayout::for_resolution(800, 600, &SherwoodButtonSprites::default());
        let mut enable = SherwoodButtonEnable::post_commit();
        enable.apply_update_go_to_exit(true, 2, false);
        (layout, enable)
    }

    /// Feed one press on the GoToExit control and derive its commands, exactly
    /// as the HUD dispatcher does.
    fn press_go_to_exit(count: u8, selection: &[engine_element::EntityId]) -> Vec<PlayerCommand> {
        let (layout, enable) = post_commit_rail();
        let rect = layout.rect(SherwoodButton::GoToExit);
        let events = [GameEvent::MouseDown(rect.x() + 2, rect.y() + 2, 1, count)];
        match sherwood_rail_press(&events, &layout, SherwoodRail::PostCommit, enable) {
            SherwoodRailPress::Button(click) => go_to_exit_commands(click, selection),
            SherwoodRailPress::Claimed => panic!("the GoToExit gate is open in this fixture"),
            SherwoodRailPress::Missed => panic!("the press missed the GoToExit rect"),
        }
    }

    /// The GoToExit press is consumed on MouseDown; its paired MouseUp lands
    /// in a later frame with no press to claim it.  That release must still be
    /// recognised as HUD-owned, otherwise `on_left_mouse_up` falls through to
    /// `on_world_click` and walks the selection to the pixel under the button
    /// instead of the deployment zone.
    #[test]
    fn mouse_release_over_sherwood_rail_is_hud_owned() {
        let (layout, _enable) = post_commit_rail();
        let rail = SherwoodRail::PostCommit;
        let rect = layout.rect(SherwoodButton::GoToExit);
        let over = [GameEvent::MouseUp(rect.x() + 2, rect.y() + 2, 1)];
        let away = [GameEvent::MouseUp(0, 0, 1)];
        let right_button = [GameEvent::MouseUp(rect.x() + 2, rect.y() + 2, 3)];

        assert!(
            sherwood_release_is_hud_owned(&over, &layout, rail),
            "a left release over the rail belongs to the HUD"
        );
        assert!(
            !sherwood_release_is_hud_owned(&away, &layout, rail),
            "a release on the world must reach the world resolver"
        );
        assert!(
            !sherwood_release_is_hud_owned(&right_button, &layout, rail),
            "only the left release is the paired world click"
        );
    }

    /// A point inside the shared 48×48 target but outside the drawn sprite
    /// must reach the same dispatch function as a press on the sprite itself.
    #[test]
    fn padded_sherwood_press_activates_the_button_instead_of_falling_through() {
        let (layout, enable) = post_commit_rail();
        let rail = SherwoodRail::PostCommit;
        let rect = layout.rect(SherwoodButton::GoToExit);
        // The fallback sprite is 80x32: the drawn bottom is y=32, the padded
        // bottom is y=40. Four pixels below the sprite is a padded hit.
        let padded = (
            rect.x() + rect.width() as i32 / 2,
            rect.y() + rect.height() as i32 + 4,
        );
        let events = [GameEvent::MouseDown(padded.0, padded.1, 1, 1)];

        match sherwood_rail_press(&events, &layout, rail, enable) {
            SherwoodRailPress::Button(click) => {
                assert_eq!(click.button, SherwoodButton::GoToExit);
            }
            SherwoodRailPress::Claimed => panic!("padded press was merely claimed"),
            SherwoodRailPress::Missed => panic!("padded press missed the control"),
        }
    }

    #[test]
    fn padded_sherwood_hover_names_the_control() {
        let (layout, _enable) = post_commit_rail();
        let rect = layout.rect(SherwoodButton::GoToExit);
        let padded = (
            rect.x() + rect.width() as i32 / 2,
            rect.y() + rect.height() as i32 + 4,
        );

        assert_eq!(
            sherwood_hover_at(&layout, padded.0, padded.1, SherwoodRail::PostCommit),
            Some(SherwoodButton::GoToExit),
            "hover reporting uses the same padded rect as dispatch"
        );
        assert_eq!(
            sherwood_hover_at(&layout, 0, 0, SherwoodRail::PostCommit),
            None,
            "an empty screen point is not a rail hover"
        );
    }

    /// The paired release over the padded band is HUD-owned too, so it cannot
    /// fall through to `on_left_mouse_up` and walk the selection on the world.
    #[test]
    fn padded_sherwood_release_is_hud_owned() {
        let (layout, _enable) = post_commit_rail();
        let rail = SherwoodRail::PostCommit;
        let rect = layout.rect(SherwoodButton::GoToExit);
        let padded = (
            rect.x() + rect.width() as i32 / 2,
            rect.y() + rect.height() as i32 + 4,
        );
        let events = [GameEvent::MouseUp(padded.0, padded.1, 1)];

        assert!(
            sherwood_release_is_hud_owned(&events, &layout, rail),
            "the padded band owns its release; it is not a world click"
        );
    }

    /// A greyed control still owns its padded pixels: the click is consumed as
    /// `Claimed`, never passed to the world behind it.
    #[test]
    fn padded_sherwood_press_on_a_closed_gate_is_claimed_not_world() {
        let (layout, mut enable) = post_commit_rail();
        enable.go_to_exit = false;
        let rect = layout.rect(SherwoodButton::GoToExit);
        let padded = (
            rect.x() + rect.width() as i32 / 2,
            rect.y() + rect.height() as i32 + 4,
        );
        let events = [GameEvent::MouseDown(padded.0, padded.1, 1, 1)];

        assert!(
            matches!(
                sherwood_rail_press(&events, &layout, SherwoodRail::PostCommit, enable),
                SherwoodRailPress::Claimed
            ),
            "a greyed control still owns its padded hit target"
        );
    }

    /// Same input pair, two outcomes: the single press dispatches the walk
    /// message the script turns into walking orders, the second press of the
    /// pair runs those orders instead.
    #[test]
    fn the_goto_exit_press_pair_walks_then_runs() {
        let selection = [pc(3), pc(7)];

        let walk = press_go_to_exit(1, &selection);
        assert!(
            matches!(
                walk.as_slice(),
                [PlayerCommand::DispatchStartupMessage {
                    msg: GO_TO_EXIT_STARTUP_MESSAGE,
                    arg1: 0,
                    arg2: 0,
                }]
            ),
            "a single press dispatches only the deployment message: {walk:?}"
        );

        let run = press_go_to_exit(2, &selection);
        assert!(
            matches!(
                run.as_slice(),
                [PlayerCommand::MakePcFast { pc_id: first }, PlayerCommand::MakePcFast { pc_id: second }]
                    if *first == selection[0] && *second == selection[1]
            ),
            "a double press runs the selection: {run:?}"
        );
    }

    /// The single press must not run: no `MakePcFast` rides along with the
    /// deployment message, whether or not anybody is selected.
    #[test]
    fn a_single_goto_exit_press_never_accelerates_the_selection() {
        for selection in [vec![pc(3)], vec![pc(3), pc(7)]] {
            let walk = press_go_to_exit(1, &selection);
            assert_eq!(
                walk.len(),
                1,
                "a single press issues exactly the walk command: {walk:?}"
            );
            assert!(
                !walk
                    .iter()
                    .any(|cmd| matches!(cmd, PlayerCommand::MakePcFast { .. })),
                "a single press must not accelerate the walk: {walk:?}"
            );
        }
    }
}

#[cfg(test)]
mod box_selection_tests {
    use super::*;
    use crate::host::test_support::{add_pc_with_status, fixture};
    use robin_engine::element::Posture;
    use robin_engine::engine::BoxSelectionHits;

    fn box_drag(host: &mut crate::host::Host, x1: f32, y1: f32, x2: f32, y2: f32) {
        host.frontend
            .input
            .start_multi_selection(engine_coordinates::MapPoint::new(x1, y1));
        host.frontend
            .input
            .update_multi_selection(engine_coordinates::MapPoint::new(x2, y2));
        host.frontend.input.latch_selection_outline();
    }

    #[test]
    fn empty_box_release_dispatches_nothing() {
        let (engine, assets, mut host) = fixture();
        box_drag(&mut host, 500.0, 500.0, 560.0, 560.0);
        let cache = PortraitCache::new();
        let mut commands = FrameCommands::new();
        let mut ctx = MouseCtx {
            engine: &engine,
            host: &mut host,
            assets: &assets,
            portrait_cache: &cache,
            frame_cmds: &mut commands,
            screen_width: 800,
            screen_height: 600,
            modifiers: InputModifiers {
                ctrl: false,
                shift: false,
                alt: false,
                plan: false,
            },
        };

        ctx.on_left_mouse_up(400, 300);

        assert!(commands.is_empty(), "empty box must dispatch no command");
    }

    #[test]
    fn shift_empty_box_release_dispatches_nothing() {
        let (engine, assets, mut host) = fixture();
        box_drag(&mut host, 500.0, 500.0, 560.0, 560.0);
        let cache = PortraitCache::new();
        let mut commands = FrameCommands::new();
        let mut ctx = MouseCtx {
            engine: &engine,
            host: &mut host,
            assets: &assets,
            portrait_cache: &cache,
            frame_cmds: &mut commands,
            screen_width: 800,
            screen_height: 600,
            modifiers: InputModifiers {
                ctrl: false,
                shift: true,
                alt: false,
                plan: false,
            },
        };

        ctx.on_left_mouse_up(400, 300);

        assert!(
            commands.is_empty(),
            "empty shift box must dispatch no command"
        );
    }

    #[test]
    fn box_over_a_hero_dispatches_box_select() {
        let (mut engine, assets, mut host) = fixture();
        add_pc_with_status(&mut engine, 50.0, 50.0, Posture::Upright, true, 100);
        box_drag(&mut host, 40.0, 40.0, 60.0, 60.0);
        let cache = PortraitCache::new();
        let mut commands = FrameCommands::new();
        let mut ctx = MouseCtx {
            engine: &engine,
            host: &mut host,
            assets: &assets,
            portrait_cache: &cache,
            frame_cmds: &mut commands,
            screen_width: 800,
            screen_height: 600,
            modifiers: InputModifiers {
                ctrl: false,
                shift: false,
                alt: false,
                plan: false,
            },
        };

        ctx.on_left_mouse_up(400, 300);

        assert!(
            commands
                .commands
                .iter()
                .any(|input| matches!(input.command, PlayerCommand::BoxSelect { .. })),
            "hero box must dispatch BoxSelect"
        );
    }

    #[test]
    fn box_selects_anything_requires_the_preference_for_soldiers() {
        let soldiers_only = BoxSelectionHits {
            heroes: 0,
            soldiers: 3,
        };
        assert!(!box_selects_anything(&soldiers_only, false));
        assert!(box_selects_anything(&soldiers_only, true));
        assert!(box_selects_anything(
            &BoxSelectionHits {
                heroes: 1,
                soldiers: 0
            },
            false
        ));
    }
}

#[cfg(test)]
mod sherwood_outcome_tests {
    use super::*;
    use crate::application::ApplicationContext;

    const NON_HOST_MESSAGE: &str = "The multiplayer host is choosing the next campaign action.";

    /// Staged pre-simulation commands as borrowed values, for `matches!`.
    fn staged(frame: &MissionFrame) -> Vec<&PlayerCommand> {
        frame
            .commands()
            .iter()
            .map(|input| &input.command)
            .collect()
    }

    fn fresh() -> (Game, Host, MissionFrame, RustCallbacks) {
        (
            Game::default(),
            Host::scratch(800.0, 600.0),
            MissionFrame::new(7),
            RustCallbacks::for_replay(ApplicationContext::default()),
        )
    }

    /// A networked host fixture. The outgoing receiver is returned to the
    /// caller because dropping it closes the worker and makes every send
    /// fail — a fixture that silently tests the refused path.
    fn net_host(
        seat: engine_player_command::PlayerId,
    ) -> (
        Host,
        std::sync::mpsc::Receiver<crate::multiplayer::NetOutbound>,
    ) {
        let mut host = Host::scratch(800.0, 600.0);
        let (net, _incoming, outgoing, _, _) = crate::multiplayer::NetChannels::new();
        host.transport = crate::host::HostTransport::test_session(net, seat);
        (host, outgoing)
    }

    /// Clicking the Sherwood HUD mission element commits the next mission, but
    /// it must also send the deployment interaction: selecting a mission that
    /// only highlights the element leaves the men on the near side of the log.
    #[test]
    fn selecting_the_next_mission_issues_the_deployment_command() {
        let (mut game, host, mut frame, _callbacks) = fresh();
        let mut enable = SherwoodButtonEnable::pre_commit();
        dispatch_sherwood_mission_choice(
            MissionChoice::StartMission,
            3,
            false,
            &mut game,
            &host,
            &mut frame,
            &mut enable,
        );
        assert!(
            matches!(
                staged(&frame).as_slice(),
                [
                    PlayerCommand::CampaignSelectNextMission {
                        mission_idx: Some(3)
                    },
                    PlayerCommand::SetMenToBlazonConversionMode { on: false },
                    PlayerCommand::DispatchStartupMessage {
                        msg: GO_TO_EXIT_STARTUP_MESSAGE,
                        arg1: 0,
                        arg2: 0,
                    },
                ]
            ),
            "the mission-element click must select the mission and then issue \
             the cross-the-log command: {:?}",
            staged(&frame)
        );

        // The blazon-conversion choice selects no mission to deploy to, so it
        // must not send the walking interaction.
        let (mut game, host, mut frame, _callbacks) = fresh();
        let mut enable = SherwoodButtonEnable::pre_commit();
        dispatch_sherwood_mission_choice(
            MissionChoice::StartMission,
            3,
            true,
            &mut game,
            &host,
            &mut frame,
            &mut enable,
        );
        assert!(
            !staged(&frame)
                .iter()
                .any(|cmd| matches!(cmd, PlayerCommand::DispatchStartupMessage { .. })),
            "blazon conversion sends no one across the log: {:?}",
            staged(&frame)
        );
    }

    /// One committed host choice is one durable event: it names the mission
    /// selected and the seat that authored it. A proposed choice (the map's
    /// cancel arm) and a guest's refused command leave the ring untouched.
    #[test]
    fn campaign_choice_event_records_mission_and_seat() {
        let _events = crate::observability::isolate_session_events();
        let mut since =
            crate::observability::events_page(None, crate::observability::MAX_PAGE).next_seq;

        let (host, _outgoing) = net_host(engine_player_command::PlayerId::HOST);
        let (mut game, _scratch, mut frame, _callbacks) = fresh();
        let mut enable = SherwoodButtonEnable::pre_commit();
        dispatch_sherwood_mission_choice(
            MissionChoice::StartMission,
            4,
            false,
            &mut game,
            &host,
            &mut frame,
            &mut enable,
        );
        let committed =
            crate::observability::events_page(Some(since), crate::observability::MAX_PAGE);
        let choices: Vec<&serde_json::Value> = committed
            .events
            .iter()
            .filter(|event| event["kind"] == "campaign_choice")
            .collect();
        assert_eq!(
            choices.len(),
            1,
            "one committed choice records exactly one event: {committed:?}"
        );
        assert_eq!(choices[0]["seat"], 0, "{committed:?}");
        assert_eq!(choices[0]["detail"]["mission_idx"], 4, "{committed:?}");

        // Cancel is a proposal, not a commit: it dispatches nothing and so
        // must record nothing.
        since = crate::observability::events_page(None, crate::observability::MAX_PAGE).next_seq;
        let (mut game, _scratch, mut frame, _callbacks) = fresh();
        let mut enable = SherwoodButtonEnable::pre_commit();
        dispatch_sherwood_mission_choice(
            MissionChoice::None,
            4,
            false,
            &mut game,
            &host,
            &mut frame,
            &mut enable,
        );
        let proposed =
            crate::observability::events_page(Some(since), crate::observability::MAX_PAGE);
        assert!(
            proposed
                .events
                .iter()
                .all(|event| event["kind"] != "campaign_choice"),
            "a proposed choice records no event: {proposed:?}"
        );

        // A guest cannot author a campaign command; the server refuses it and
        // there is no commit to record.
        since = crate::observability::events_page(None, crate::observability::MAX_PAGE).next_seq;
        let (guest, _guest_outgoing) = net_host(engine_player_command::PlayerId(1));
        let (mut game, _scratch, mut frame, _callbacks) = fresh();
        let mut enable = SherwoodButtonEnable::pre_commit();
        dispatch_sherwood_mission_choice(
            MissionChoice::StartMission,
            4,
            false,
            &mut game,
            &guest,
            &mut frame,
            &mut enable,
        );
        let refused =
            crate::observability::events_page(Some(since), crate::observability::MAX_PAGE);
        assert!(
            refused
                .events
                .iter()
                .all(|event| event["kind"] != "campaign_choice"),
            "a guest's refused command records no event: {refused:?}"
        );
    }

    /// A choice is committed only when its replicated command reaches the
    /// transport worker. A live worker is the control: it accepts the command
    /// and records the event. With the worker gone the send fails, so the
    /// mouse route must leave the ring untouched.
    #[test]
    fn campaign_choice_event_absent_when_mouse_send_fails() {
        let _events = crate::observability::isolate_session_events();

        let (net, _incoming, outgoing, _, _) = crate::multiplayer::NetChannels::new();
        let mut live = Host::scratch(800.0, 600.0);
        live.transport =
            crate::host::HostTransport::test_session(net, engine_player_command::PlayerId::HOST);
        let (mut game, _scratch, mut frame, _callbacks) = fresh();
        let mut enable = SherwoodButtonEnable::pre_commit();
        dispatch_sherwood_mission_choice(
            MissionChoice::StartMission,
            4,
            false,
            &mut game,
            &live,
            &mut frame,
            &mut enable,
        );
        let control = crate::observability::events_page(None, crate::observability::MAX_PAGE);
        assert_eq!(
            control
                .events
                .iter()
                .filter(|event| event["kind"] == "campaign_choice")
                .count(),
            1,
            "the live worker commits and records the choice: {control:?}"
        );
        assert!(
            matches!(
                outgoing.recv().expect("the command reached the worker"),
                crate::multiplayer::NetOutbound::Input {
                    command: PlayerCommand::CampaignSelectNextMission {
                        mission_idx: Some(4)
                    },
                    ..
                }
            ),
            "the control really put the choice on the wire"
        );

        let since =
            crate::observability::events_page(None, crate::observability::MAX_PAGE).next_seq;
        let (dead_net, _incoming, outgoing_dead, _, _) = crate::multiplayer::NetChannels::new();
        drop(outgoing_dead);
        let mut dead = Host::scratch(800.0, 600.0);
        dead.transport = crate::host::HostTransport::test_session(
            dead_net,
            engine_player_command::PlayerId::HOST,
        );
        let (mut game, _scratch, mut frame, _callbacks) = fresh();
        let mut enable = SherwoodButtonEnable::pre_commit();
        dispatch_sherwood_mission_choice(
            MissionChoice::StartMission,
            5,
            false,
            &mut game,
            &dead,
            &mut frame,
            &mut enable,
        );
        let failed = crate::observability::events_page(Some(since), crate::observability::MAX_PAGE);
        assert!(
            failed
                .events
                .iter()
                .all(|event| event["kind"] != "campaign_choice"),
            "a failed send is not a committed choice: {failed:?}"
        );
    }

    /// Every `SherwoodConfirmationAction` and every `MissionChoice` arm of the
    /// live driver dispatches its documented command (or queues its save and
    /// exits), driven through the same seam `drive_sherwood_modal_flow` calls.
    #[test]
    fn sherwood_confirmation_arms_dispatch_their_commands() {
        // LeaveWonMission: quit request and nothing else.
        {
            let (mut game, mut host, mut frame, mut callbacks) = fresh();
            let action = dispatch_sherwood_confirmation(
                SherwoodConfirmationAction::LeaveWonMission,
                || unreachable!("leaving does not resolve a mission id"),
                &mut game,
                &mut host,
                &mut frame,
                &mut callbacks,
            );
            assert!(matches!(action, HandlerAction::Proceed));
            assert!(
                matches!(
                    staged(&frame).as_slice(),
                    [PlayerCommand::QuitMissionRequested]
                ),
                "LeaveWonMission dispatches only QuitMissionRequested: {:?}",
                staged(&frame)
            );
        }

        // ReturnToMap: no command, map reopens with the mission still committed.
        {
            let (mut game, mut host, mut frame, mut callbacks) = fresh();
            let action = dispatch_sherwood_confirmation(
                SherwoodConfirmationAction::ReturnToMap,
                || unreachable!("returning does not resolve a mission id"),
                &mut game,
                &mut host,
                &mut frame,
                &mut callbacks,
            );
            assert!(matches!(action, HandlerAction::Proceed));
            assert!(
                staged(&frame).is_empty(),
                "ReturnToMap dispatches no command"
            );
            assert!(game.persistent.campaign_map_active);
        }

        // Blazon start: unselect + convert + mirror the mode off, reopen the map.
        {
            let (mut game, mut host, mut frame, mut callbacks) = fresh();
            let action = dispatch_sherwood_confirmation(
                SherwoodConfirmationAction::StartMission {
                    men_to_blazon: true,
                },
                || unreachable!("blazon start does not resolve a mission id"),
                &mut game,
                &mut host,
                &mut frame,
                &mut callbacks,
            );
            assert!(matches!(action, HandlerAction::Proceed));
            assert!(
                matches!(
                    staged(&frame).as_slice(),
                    [
                        PlayerCommand::UnselectAllPcs,
                        PlayerCommand::CampaignConvertSelectedPeasantsToBlazons,
                        PlayerCommand::SetMenToBlazonConversionMode { on: false },
                    ]
                ),
                "blazon start dispatches unselect + convert + mode off: {:?}",
                staged(&frame)
            );
            assert!(game.persistent.campaign_map_active);
            assert!(game.persistent.campaign_map_displayed);
            assert!(!game.is_men_to_blazon_conversion());
        }

        // Normal start: harvest, queue the Sherwood save, and leave the level.
        {
            let (mut game, mut host, mut frame, mut callbacks) = fresh();
            let action = dispatch_sherwood_confirmation(
                SherwoodConfirmationAction::StartMission {
                    men_to_blazon: false,
                },
                || 42,
                &mut game,
                &mut host,
                &mut frame,
                &mut callbacks,
            );
            assert!(
                matches!(action, HandlerAction::Exit(GameCode::LevelInterrupted)),
                "normal start exits the level for the Sherwood save: {action:?}"
            );
            assert!(
                matches!(
                    staged(&frame).as_slice(),
                    [PlayerCommand::CampaignHarvestProductionSectorState]
                ),
                "normal start harvests the production sector: {:?}",
                staged(&frame)
            );
            assert!(
                matches!(
                    callbacks.pending_request(),
                    Some(SaveLoadRequest::Sherwood { mission_id: 42 })
                ),
                "normal start queues the Sherwood save for the resolved mission"
            );
        }

        // Mission start: select the mission, mirror blazon mode, re-arm the rail.
        {
            let (mut game, host, mut frame, _callbacks) = fresh();
            let mut enable = SherwoodButtonEnable::pre_commit();
            dispatch_sherwood_mission_choice(
                MissionChoice::StartMission,
                3,
                true,
                &mut game,
                &host,
                &mut frame,
                &mut enable,
            );
            assert!(
                matches!(
                    staged(&frame).as_slice(),
                    [
                        PlayerCommand::CampaignSelectNextMission {
                            mission_idx: Some(3)
                        },
                        PlayerCommand::SetMenToBlazonConversionMode { on: true },
                    ]
                ),
                "mission start selects the mission and mirrors blazon mode: {:?}",
                staged(&frame)
            );
            assert!(game.is_men_to_blazon_conversion());
            let post = SherwoodButtonEnable::post_commit();
            assert_eq!(enable.go_to_exit, post.go_to_exit);
            assert_eq!(enable.start_mission, post.start_mission);
            assert_eq!(enable.perks_panel, post.perks_panel);
            assert!(!game.persistent.campaign_map_displayed);
        }

        // ShowPendingMissions: swap the pending set and reopen the map.
        {
            let (mut game, host, mut frame, _callbacks) = fresh();
            let mut enable = SherwoodButtonEnable::pre_commit();
            dispatch_sherwood_mission_choice(
                MissionChoice::ShowPendingMissions,
                3,
                false,
                &mut game,
                &host,
                &mut frame,
                &mut enable,
            );
            assert!(
                matches!(
                    staged(&frame).as_slice(),
                    [PlayerCommand::CampaignSwapPendingToAccessibleMissions]
                ),
                "show-pending swaps the mission set: {:?}",
                staged(&frame)
            );
            assert!(game.persistent.campaign_map_active);
        }

        // None: just reopen the map, dispatch nothing.
        {
            let (mut game, host, mut frame, _callbacks) = fresh();
            let mut enable = SherwoodButtonEnable::pre_commit();
            dispatch_sherwood_mission_choice(
                MissionChoice::None,
                3,
                false,
                &mut game,
                &host,
                &mut frame,
                &mut enable,
            );
            assert!(staged(&frame).is_empty(), "None dispatches no command");
            assert!(game.persistent.campaign_map_active);
        }
    }

    /// A real mission-commit command, staged by a dispatch stand-in so the
    /// no-launch assertions on re-entry and cancel are falsifiable.
    fn stage_commit(frame: &mut MissionFrame) {
        let offline = Host::scratch(800.0, 600.0);
        dispatch_local_command(
            &offline.transport,
            &mut frame.stage_commands(),
            &PlayerCommand::CampaignSelectNextMission {
                mission_idx: Some(3),
            },
        );
    }

    /// A pending reshow tears the modal down and re-enters it: the map stays
    /// active, the choice dispatch is skipped and no mission is committed.
    #[test]
    fn redisplay_reenters_the_map_without_launching() {
        {
            let (mut game, _host, mut frame, _callbacks) = fresh();
            game.show_campaign_map();
            let exit = run_campaign_map_exit(CampaignMapChoice::Redisplay, &mut game, || {
                stage_commit(&mut frame)
            });
            assert!(exit.reenter, "a reshow re-enters the map");
            assert!(!exit.redisplay_requested);
            assert!(game.persistent.campaign_map_active);
            assert!(
                staged(&frame).is_empty(),
                "a reshow must not launch a mission: {:?}",
                staged(&frame)
            );
        }

        // Control: an ordinary choice closes the map and really runs the
        // dispatch continuation, so the emptiness above is meaningful.
        {
            let (mut game, _host, mut frame, _callbacks) = fresh();
            game.show_campaign_map();
            let exit =
                run_campaign_map_exit(CampaignMapChoice::SelectMission(3), &mut game, || {
                    stage_commit(&mut frame)
                });
            assert!(!exit.reenter);
            assert!(!game.persistent.campaign_map_active);
            assert!(
                matches!(
                    staged(&frame).as_slice(),
                    [PlayerCommand::CampaignSelectNextMission {
                        mission_idx: Some(3)
                    }]
                ),
                "the control must stage the commit: {:?}",
                staged(&frame)
            );
        }

        // A reshow after leaving LevelInProgress must not loop forever: the
        // map closes and the tail dispatch runs.
        {
            let (mut game, _host, mut frame, _callbacks) = fresh();
            game.show_campaign_map();
            game.operation.set(GameCode::Quit);
            let exit = run_campaign_map_exit(CampaignMapChoice::Redisplay, &mut game, || {
                stage_commit(&mut frame)
            });
            assert!(!exit.reenter);
            assert!(!game.persistent.campaign_map_active);
            assert!(
                !staged(&frame).is_empty(),
                "the non-LevelInProgress tail must still dispatch"
            );
        }
    }

    /// Selecting a pin opens the description modal; cancelling there re-opens
    /// the map with no mission committed. The direct-commit continuation is a
    /// real command probe, so neither half can pass vacuously.
    #[test]
    fn cancelling_after_selection_commits_no_mission() {
        let (mut game, host, mut frame, _callbacks) = fresh();
        let mut enable = SherwoodButtonEnable::pre_commit();

        let selection = open_map_selection(
            true,
            || "description opened",
            || {
                stage_commit(&mut frame);
                "committed"
            },
        );
        assert_eq!(
            selection,
            MapSelectionExit::Description("description opened")
        );
        assert!(
            staged(&frame).is_empty(),
            "a selection must not commit: {:?}",
            staged(&frame)
        );

        // The modal's Cancel is MissionChoice::None: the driver re-opens the
        // map without dispatching a campaign selection.
        dispatch_sherwood_mission_choice(
            MissionChoice::None,
            3,
            false,
            &mut game,
            &host,
            &mut frame,
            &mut enable,
        );
        assert!(
            staged(&frame).is_empty(),
            "cancelling after selection must not commit: {:?}",
            staged(&frame)
        );
        assert!(game.persistent.campaign_map_active);

        // Control: without menu resources the legacy direct commit really
        // runs the probe, proving the dispatch channel is live.
        let (_game, _host, mut fallback_frame, _callbacks) = fresh();
        let fallback = open_map_selection(
            false,
            || unreachable!("no menu resources: no description modal"),
            || stage_commit(&mut fallback_frame),
        );
        assert_eq!(fallback, MapSelectionExit::Commit(()));
        assert!(
            matches!(
                staged(&fallback_frame).as_slice(),
                [PlayerCommand::CampaignSelectNextMission {
                    mission_idx: Some(3)
                }]
            ),
            "the legacy fallback must commit: {:?}",
            staged(&fallback_frame)
        );
    }

    /// Stand-in for the renderer-bound remainder of the handler. It stages a
    /// real command and a real save request so the refused path's silence is
    /// observable on both channels rather than trivially true.
    fn stage_probe(frame: &mut MissionFrame, callbacks: &mut RustCallbacks) {
        let offline = Host::scratch(800.0, 600.0);
        dispatch_local_command(
            &offline.transport,
            &mut frame.stage_commands(),
            &PlayerCommand::QuitMissionRequested,
        );
        callbacks.queue_operation(SaveLoadRequest::QuickSave { mission_id: 7 });
    }

    /// A networked client cannot drive the overlay: it is refused with the
    /// host-only message and the continuation that would stage commands never
    /// runs. The admitted cases run it, proving the observation is live.
    #[test]
    fn non_host_cannot_drive_the_sherwood_overlay() {
        // Control: an admitted seat runs the continuation, and both observation
        // channels really capture what it stages.
        let (mut game, host, mut frame, mut callbacks) = fresh();
        assert_eq!(
            run_sherwood_overlay_entrance(
                &mut game,
                &host,
                true,
                false,
                &mut frame,
                &mut callbacks,
                stage_probe
            ),
            SherwoodOverlayEntrance::Allowed
        );
        assert!(
            matches!(
                staged(&frame).as_slice(),
                [PlayerCommand::QuitMissionRequested]
            ),
            "the admitted path must stage its command: {:?}",
            staged(&frame)
        );
        assert!(matches!(
            callbacks.pending_request(),
            Some(SaveLoadRequest::QuickSave { mission_id: 7 })
        ));
        assert!(game.message_text.is_empty());

        // Refused with an active map: same continuation, nothing reaches either
        // channel, while the host-only message is published.
        let (mut game, _host, mut frame, mut callbacks) = fresh();
        let (client, _client_outgoing) = net_host(engine_player_command::PlayerId(1));
        assert_eq!(
            run_sherwood_overlay_entrance(
                &mut game,
                &client,
                true,
                false,
                &mut frame,
                &mut callbacks,
                stage_probe
            ),
            SherwoodOverlayEntrance::Refused,
            "a networked client with the map active is refused"
        );
        assert_eq!(game.message_text, NON_HOST_MESSAGE);
        assert_eq!(game.message_delay, 100);
        assert!(
            staged(&frame).is_empty(),
            "a refusal must not reach the command channel: {:?}",
            staged(&frame)
        );
        assert!(
            callbacks.pending_request().is_none(),
            "a refusal must not reach the save-request channel"
        );

        // A live flow alone (no active map) also refuses the client, and the
        // continuation is suppressed there too.
        let (mut game, _host, mut frame, mut callbacks) = fresh();
        assert_eq!(
            run_sherwood_overlay_entrance(
                &mut game,
                &client,
                false,
                true,
                &mut frame,
                &mut callbacks,
                stage_probe
            ),
            SherwoodOverlayEntrance::Refused,
            "a live flow alone also refuses the client"
        );
        assert_eq!(game.message_text, NON_HOST_MESSAGE);
        assert!(staged(&frame).is_empty());
        assert!(callbacks.pending_request().is_none());

        // The host stays admitted, runs the continuation, and shows no refusal.
        let (host, _outgoing) = net_host(engine_player_command::PlayerId::HOST);
        let (mut game, _host, mut frame, mut callbacks) = fresh();
        assert_eq!(
            run_sherwood_overlay_entrance(
                &mut game,
                &host,
                true,
                true,
                &mut frame,
                &mut callbacks,
                stage_probe
            ),
            SherwoodOverlayEntrance::Allowed
        );
        assert!(matches!(
            staged(&frame).as_slice(),
            [PlayerCommand::QuitMissionRequested]
        ));
        assert!(game.message_text.is_empty());

        // An offline seat has no host to refuse, so it stays admitted too.
        let (mut game, host, mut frame, mut callbacks) = fresh();
        assert_eq!(
            run_sherwood_overlay_entrance(
                &mut game,
                &host,
                true,
                true,
                &mut frame,
                &mut callbacks,
                stage_probe
            ),
            SherwoodOverlayEntrance::Allowed,
            "an offline seat has no host to refuse"
        );
        assert!(matches!(
            staged(&frame).as_slice(),
            [PlayerCommand::QuitMissionRequested]
        ));
        assert!(game.message_text.is_empty());
    }
}

#[cfg(test)]
mod touch_quick_group_tests {
    use super::*;
    use crate::host::test_support::fixture;
    use crate::input_translator::TouchQuickGroupMode;

    fn click_ctx<'a>(
        engine: &'a Engine,
        assets: &'a engine_api::LevelAssets,
        host: &'a mut Host,
        commands: &'a mut FrameCommands,
        cache: &'a PortraitCache,
        shift: bool,
    ) -> MouseCtx<'a> {
        MouseCtx {
            engine,
            host,
            assets,
            portrait_cache: cache,
            frame_cmds: commands,
            screen_width: 800,
            screen_height: 600,
            modifiers: InputModifiers {
                ctrl: false,
                shift,
                alt: false,
                plan: false,
            },
        }
    }

    fn visage_hit(pc_id: engine_element::EntityId, slot: u8) -> ui_panel::PortraitHit {
        ui_panel::PortraitHit {
            slot,
            pc_id,
            target: PortraitTarget::Pc(pc_id),
            area: PortraitHitArea::Visage,
            is_burned: false,
        }
    }

    /// `(assign, index)` for the first quick-group command, if any. A tuple
    /// keeps the assertion independent of `PlayerCommand` not implementing
    /// `PartialEq`.
    fn quick_group_command(commands: &FrameCommands) -> Option<(bool, u8)> {
        commands
            .commands
            .iter()
            .find_map(|input| match &input.command {
                PlayerCommand::AssignQuickGroup { index } => Some((true, *index)),
                PlayerCommand::RecallQuickGroup { index } => Some((false, *index)),
                _ => None,
            })
    }

    fn start_touch_click(host: &mut Host) {
        host.frontend
            .route_touch_click_source(&GameEvent::TouchClickSource { pressed: true });
    }

    #[test]
    fn touch_quick_group_latched_portrait_tap_dispatches_slot_command() {
        let (mut engine, assets, mut host) = fixture();
        let pc_id = crate::host::test_support::add_pc_with_status(
            &mut engine,
            50.0,
            50.0,
            Posture::Upright,
            true,
            100,
        );
        let cache = PortraitCache::new();

        host.frontend.cycle_touch_quick_group_mode();
        assert_eq!(
            host.frontend.touch_quick_group_mode(),
            TouchQuickGroupMode::Assign
        );
        start_touch_click(&mut host);
        let mut commands = FrameCommands::new();
        click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false)
            .on_normal_portrait_click(&visage_hit(pc_id, 3));
        assert_eq!(
            quick_group_command(&commands),
            Some((true, 3)),
            "assign mode must store the tapped portrait slot"
        );
        assert!(
            !commands.commands.iter().any(|input| matches!(
                input.command,
                PlayerCommand::SelectPc { .. } | PlayerCommand::SelectByPortrait { .. }
            )),
            "a latched tap must not also reselect the portrait"
        );

        host.frontend.cycle_touch_quick_group_mode();
        assert_eq!(
            host.frontend.touch_quick_group_mode(),
            TouchQuickGroupMode::Recall
        );
        start_touch_click(&mut host);
        let mut commands = FrameCommands::new();
        click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false)
            .on_normal_portrait_click(&visage_hit(pc_id, 7));
        assert_eq!(
            quick_group_command(&commands),
            Some((false, 7)),
            "recall mode must recall the tapped portrait slot"
        );
    }

    #[test]
    fn touch_click_source_survives_deferred_release_across_frame_boundary() {
        let (mut engine, assets, mut host) = fixture();
        let pc_id = crate::host::test_support::add_pc_with_status(
            &mut engine,
            50.0,
            50.0,
            Posture::Upright,
            true,
            100,
        );
        let cache = PortraitCache::new();
        let x = i32::from(ui_panel::slot_left_x(800, 0, 5)) + 50;
        let y = 550;
        let hit = ui_panel::hit_test_portrait_detailed(
            &engine.presentation_view(),
            host.transport.local_seat(),
            &cache,
            800,
            600,
            x as f32,
            y as f32,
        )
        .expect("the click must land on a portrait slot");
        assert_eq!(hit.pc_id, pc_id);

        host.frontend.cycle_touch_quick_group_mode();
        assert_eq!(
            host.frontend.touch_quick_group_mode(),
            TouchQuickGroupMode::Assign
        );
        let mut commands = FrameCommands::new();

        // Frame 1: the immediate press marker and paired button-1 MouseDown.
        handle_mouse_input(
            click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false),
            &[
                GameEvent::TouchClickSource { pressed: true },
                GameEvent::MouseDown(x, y, 1, 1),
            ],
            None,
            false,
        );
        assert!(host.frontend.touch_primary_click());

        // Frame boundary. The old frame-start clear erased in-flight
        // provenance here, so the deferred release resolved as a selection.
        host.frontend.clear_touch_click_source();
        assert!(
            host.frontend.touch_primary_click(),
            "a press awaiting its deferred release must survive a frame boundary"
        );

        // Frame 2: the deferred release batch resolves the portrait click.
        handle_mouse_input(
            click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false),
            &[
                GameEvent::MouseUp(x, y, 1),
                GameEvent::TouchClickSource { pressed: false },
            ],
            None,
            false,
        );
        assert_eq!(
            quick_group_command(&commands),
            Some((true, hit.slot)),
            "a touch tap split across frames must still emit the quick-group command"
        );
        assert!(
            !commands.commands.iter().any(|input| matches!(
                input.command,
                PlayerCommand::SelectPc { .. } | PlayerCommand::SelectByPortrait { .. }
            )),
            "the deferred release must not fall through to portrait selection"
        );
        assert!(!host.frontend.touch_primary_click());
    }

    #[test]
    fn touch_primary_cancel_event_uses_pointer_cancel_semantics() {
        let (engine, assets, mut host) = fixture();
        let cache = PortraitCache::new();
        let mut commands = FrameCommands::new();

        handle_mouse_input(
            click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false),
            &[GameEvent::TouchClickSource { pressed: true }],
            None,
            false,
        );
        assert!(host.frontend.touch_primary_click());

        // A future emitter may name the primary cancel explicitly instead of
        // collapsing it into `PointerCancel`. Both spellings must retire the
        // same state, and neither may panic in this consumer.
        handle_mouse_input(
            click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false),
            &[GameEvent::TouchDragCancelled { button: 1 }],
            None,
            false,
        );
        assert!(
            !host.frontend.touch_primary_click(),
            "primary touch cancel retires pending click provenance"
        );

        host.frontend
            .route_touch_click_source(&GameEvent::TouchClickSource { pressed: true });
        handle_mouse_input(
            click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false),
            &[GameEvent::PointerCancel],
            None,
            false,
        );
        assert!(
            !host.frontend.touch_primary_click(),
            "physical-style PointerCancel keeps the same semantics"
        );
    }

    #[test]
    fn touch_click_source_cancel_and_reset_retire_pending_provenance() {
        let (engine, assets, mut host) = fixture();
        let cache = PortraitCache::new();
        let mut commands = FrameCommands::new();

        handle_mouse_input(
            click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false),
            &[GameEvent::TouchClickSource { pressed: true }],
            None,
            false,
        );
        assert!(host.frontend.touch_primary_click());
        host.frontend.clear_touch_click_source();
        assert!(
            host.frontend.touch_primary_click(),
            "a pending click's provenance survives a frame boundary hint"
        );

        handle_mouse_input(
            click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false),
            &[GameEvent::PointerCancel],
            None,
            false,
        );
        assert!(!host.frontend.touch_primary_click());

        host.frontend
            .route_touch_click_source(&GameEvent::TouchClickSource { pressed: true });
        host.frontend.cancel_touch_quick_group_mode();
        assert!(!host.frontend.touch_primary_click());
    }

    #[test]
    fn touch_quick_group_armed_physical_click_keeps_selection() {
        let (mut engine, assets, mut host) = fixture();
        let pc_id = crate::host::test_support::add_pc_with_status(
            &mut engine,
            50.0,
            50.0,
            Posture::Upright,
            true,
            100,
        );
        let cache = PortraitCache::new();

        // The latch is armed, but no touch source marker accompanies this
        // left press: it is a physical mouse click and must still select.
        host.frontend.cycle_touch_quick_group_mode();
        assert_eq!(
            host.frontend.touch_quick_group_mode(),
            TouchQuickGroupMode::Assign
        );
        assert!(!host.frontend.touch_primary_click());
        let mut commands = FrameCommands::new();
        click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false)
            .on_normal_portrait_click(&visage_hit(pc_id, 5));
        assert_eq!(
            quick_group_command(&commands),
            None,
            "a physical left click must never consume the quick-group latch"
        );
        assert!(
            commands.commands.iter().any(|input| matches!(
                input.command,
                PlayerCommand::SelectPc { pc_id: clicked, .. } if clicked == pc_id
            )),
            "the armed latch must not change physical portrait selection"
        );
    }

    #[test]
    fn touch_quick_group_unlatched_touch_tap_keeps_selection() {
        let (mut engine, assets, mut host) = fixture();
        let pc_id = crate::host::test_support::add_pc_with_status(
            &mut engine,
            50.0,
            50.0,
            Posture::Upright,
            true,
            100,
        );
        let cache = PortraitCache::new();

        // A touch tap with no latch is still an ordinary selection.
        assert_eq!(
            host.frontend.touch_quick_group_mode(),
            TouchQuickGroupMode::Off
        );
        start_touch_click(&mut host);
        let mut commands = FrameCommands::new();
        click_ctx(&engine, &assets, &mut host, &mut commands, &cache, false)
            .on_normal_portrait_click(&visage_hit(pc_id, 6));
        assert_eq!(quick_group_command(&commands), None);
        assert!(
            commands.commands.iter().any(|input| matches!(
                input.command,
                PlayerCommand::SelectPc { pc_id: clicked, .. } if clicked == pc_id
            )),
            "an unlatched touch tap keeps the existing selection behavior"
        );
    }

    #[test]
    fn touch_quick_group_unlatched_and_keyboard_paths_keep_selection_behavior() {
        let (mut engine, assets, mut host) = fixture();
        let pc_id = crate::host::test_support::add_pc_with_status(
            &mut engine,
            50.0,
            50.0,
            Posture::Upright,
            true,
            100,
        );
        let cache = PortraitCache::new();

        for shift in [false, true] {
            let mut commands = FrameCommands::new();
            click_ctx(&engine, &assets, &mut host, &mut commands, &cache, shift)
                .on_normal_portrait_click(&visage_hit(pc_id, 2));
            assert_eq!(quick_group_command(&commands), None);
            assert!(
                commands.commands.iter().any(|input| matches!(
                    input.command,
                    PlayerCommand::SelectPc { pc_id: clicked, .. } if clicked == pc_id
                )),
                "unlatched taps and physical Shift still take the ordinary selection path"
            );
        }

        // Secondary gestures never consult the latch: routing button 3 around
        // the HUD control left it untouched, and a latched tap consumes only
        // the quick-group command.
        host.frontend.cycle_touch_quick_group_mode();
        assert!(!host.frontend.route_touch_quick_group_event(
            &GameEvent::MouseDown(100, 60, 3, 1),
            true,
            |x, _| x == 100,
        ));
        assert_eq!(
            host.frontend.touch_quick_group_mode(),
            TouchQuickGroupMode::Assign,
            "a secondary press must not cycle the latch"
        );
    }
}
