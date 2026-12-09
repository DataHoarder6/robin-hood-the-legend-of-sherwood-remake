//! Recoverable save-store admission. Failed admission never constructs an empty
//! writable store, and Retry only repeats the store's validated open operation.

use crate::ingame_menu::widget_bridge::ModalScreenIo;
use serde::{Deserialize, Serialize};

use crate::host::ApplicationContext;
use crate::ingame_menu::layout::{self, MenuRect, MenuTransform};
use crate::ingame_menu::resources::{IngameMenuResources, MT_BTN_OK, MT_BTN_QUIT_GAME};
use crate::ingame_menu::widget_bridge::{self, ModalCursor, ModalInputState};
use crate::localization::PortTextKey;
use crate::renderer::Renderer;
use crate::savegame::SaveGameManager;
use crate::window::GameWindow;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("Cannot open save store: {detail}")]
pub struct SaveStoreOpenError {
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryChoice {
    Retry,
    OpenReadOnly,
    Cancel,
    Exit,
}

/// Runtime ownership is deliberately not serializable.
pub enum OpenedSaveStore {
    Ready(SaveGameManager),
    Cancelled,
    ExitRequested,
}

pub fn try_open(context: &ApplicationContext) -> Result<SaveGameManager, SaveStoreOpenError> {
    SaveGameManager::open_for_context(context).map_err(|detail| SaveStoreOpenError { detail })
}

/// The same controller is exercised by tests with real filesystem admission.
/// Only `Ok(manager)` grants access; cancelling an error cannot manufacture one.
fn retry<T>(open: impl FnOnce() -> Result<T, String>) -> Result<T, SaveStoreOpenError> {
    open().map_err(|detail| SaveStoreOpenError { detail })
}

fn recovery_choice(event: &crate::gfx_types::GameEvent) -> Option<RecoveryChoice> {
    use crate::gfx_types::{GameEvent, Keycode};
    match event {
        GameEvent::Quit => Some(RecoveryChoice::Exit),
        GameEvent::KeyDown {
            keycode: Keycode::Escape,
            ..
        } => Some(RecoveryChoice::Cancel),
        GameEvent::KeyDown {
            keycode: Keycode::Return | Keycode::KpEnter,
            ..
        } => Some(RecoveryChoice::Retry),
        _ => None,
    }
}

/// Runtime input/capture ownership spans the entire recovery episode, including
/// failed retries. A stationary pointer must not need a new motion event after
/// the store opener returns another error.
struct RecoveryDialog {
    input: ModalInputState,
    scroll: usize,
    labels: [String; 3],
    frame: crate::widget::FrameWnd,
}

impl RecoveryDialog {
    fn new(labels: [String; 3], width: i32, height: i32) -> Self {
        Self {
            frame: recovery_frame(&labels, width, height),
            labels,
            input: ModalInputState::new(),
            scroll: 0,
        }
    }

    fn handle_events(
        &mut self,
        events: &[crate::gfx_types::GameEvent],
        transform: MenuTransform,
    ) -> Option<RecoveryChoice> {
        let mut choice = None;
        for event in events {
            self.input.update_from_event(event, transform);
            scroll_diagnostic(&mut self.scroll, event);
            if choice != Some(RecoveryChoice::Exit)
                && let Some(action) = recovery_choice(event)
            {
                choice = Some(action);
            }
        }
        let events = self.frame.process_input(&self.input.as_widget_input());
        self.input.end_frame();
        if choice != Some(RecoveryChoice::Exit)
            && let Some(id) = widget_bridge::find_activated(&events)
        {
            choice = Some(match id {
                0 => RecoveryChoice::Retry,
                1 => RecoveryChoice::OpenReadOnly,
                2 => RecoveryChoice::Exit,
                _ => unreachable!("recovery button id"),
            });
        }
        choice
    }
}

/// Small existing-assets dialog. It yields every frame, handles native/browser
/// close events and uses existing localized Cancel/Quit action labels.
async fn choose_recovery(
    context: &ApplicationContext,
    window: &mut GameWindow,
    renderer: &mut Renderer,
    resources: &IngameMenuResources,
    cursor: Option<&ModalCursor<'_>>,
    error: &SaveStoreOpenError,
    dialog: &mut RecoveryDialog,
) -> RecoveryChoice {
    loop {
        context.poll_leaderboard_receipts();
        let (events, transform) = layout::poll_events_with_transform(window, renderer);
        if let Some(choice) = dialog.handle_events(&events, transform) {
            if choice == RecoveryChoice::Exit {
                window.close_requested = true;
            }
            return choice;
        }
        layout::enter_modal_gpu_phase(renderer);
        layout::dim_screen(renderer);
        layout::draw_fallback_panel(
            renderer,
            transform,
            &MenuRect {
                x: 35,
                y: 70,
                w: 570,
                h: 340,
            },
        );
        // Buttons reuse the engine's localized Cancel/Quit entries; the
        // guidance sentence itself is port-owned catalogue text so every
        // language states the same no-files-reset guarantee. The diagnostic
        // stays the backend's exact text, never a guessed repair suggestion.
        let detail = error.to_string();
        let message = context
            .format_port_text(
                PortTextKey::SaveRecoveryGuidance,
                &[
                    ("retry", dialog.labels[0].as_str()),
                    ("read_only", dialog.labels[1].as_str()),
                    ("quit", dialog.labels[2].as_str()),
                    ("error", detail.as_str()),
                ],
            )
            .expect("save recovery guidance has a complete localized template");
        draw_diagnostic(renderer, resources, transform, &message, &mut dialog.scroll);
        widget_bridge::draw_frame_buttons(renderer, resources, transform, &dialog.frame);
        if let Some(cursor) = cursor {
            cursor.draw(renderer, &dialog.input);
        }
        renderer.present();
        crate::window::sleep_ui_frame().await;
    }
}

fn recovery_frame(labels: &[String; 3], width: i32, height: i32) -> crate::widget::FrameWnd {
    widget_bridge::make_button_frame(&[
        (0, &labels[0], 70, 360, width, height),
        (1, &labels[1], 260, 360, width, height),
        (2, &labels[2], 450, 360, width, height),
    ])
}

fn notice_frame(label: &str, width: i32, height: i32) -> crate::widget::FrameWnd {
    widget_bridge::make_button_frame(&[(0, label, (640 - width) / 2, 360, width, height)])
}

fn scroll_diagnostic(scroll: &mut usize, event: &crate::gfx_types::GameEvent) {
    use crate::gfx_types::{GameEvent, Keycode};
    match event {
        GameEvent::KeyDown {
            keycode: Keycode::Down,
            ..
        } => *scroll = scroll.saturating_add(1),
        GameEvent::KeyDown {
            keycode: Keycode::Up,
            ..
        } => *scroll = scroll.saturating_sub(1),
        GameEvent::MouseWheel(dy) if *dy < 0 => *scroll = scroll.saturating_add(1),
        GameEvent::MouseWheel(dy) if *dy > 0 => *scroll = scroll.saturating_sub(1),
        _ => {}
    }
}

fn draw_diagnostic(
    renderer: &mut Renderer,
    resources: &IngameMenuResources,
    transform: MenuTransform,
    message: &str,
    scroll: &mut usize,
) {
    let font = resources
        .menu_text_font_any()
        .expect("save recovery requires menu text font");
    let line_height = i32::try_from(font.height())
        .expect("menu font height fits signed coordinates")
        .max(1);
    let visible = (250 / line_height).max(1) as usize;
    // This wrapper splits overlong individual path components at character
    // boundaries as well as wrapping normal words. Every diagnostic line can
    // be reached; a long backend error is never silently truncated.
    let wrapped = layout::wrap_text_for_box_font(font, message, 530, usize::MAX);
    *scroll = (*scroll).min(wrapped.lines.len().saturating_sub(visible));
    for (index, line) in wrapped.lines.iter().skip(*scroll).take(visible).enumerate() {
        layout::render_text_virt_font(
            renderer,
            font,
            transform,
            &line.text,
            55,
            90 + index as i32 * line_height,
        );
    }
}

/// Nonblocking acknowledgement used by both picker scheduling adapters.
/// This runtime owner is not deserialized; its diagnostic is plain data.
pub(crate) struct ErrorNotice {
    message: String,
    scroll: usize,
    input: ModalInputState,
    frame: Option<crate::widget::FrameWnd>,
}

impl ErrorNotice {
    pub(crate) fn new(message: String) -> Self {
        Self {
            message,
            scroll: 0,
            input: ModalInputState::new(),
            frame: None,
        }
    }

    /// `true` means acknowledged; a close request also stays set on the window
    /// so the adapter can propagate it instead of consuming it as an OK click.
    pub(crate) fn tick(&mut self, io: &mut ModalScreenIo<'_, '_>) -> bool {
        let window = &mut *io.window;
        let renderer = &mut *io.renderer;
        let resources = io.resources;
        let cursor = io.cursor;
        let (events, transform) = layout::poll_events_with_transform(window, renderer);
        let mut dismissed = false;
        for event in events {
            self.input.update_from_event(&event, transform);
            scroll_diagnostic(&mut self.scroll, &event);
            if let Some(choice) = recovery_choice(&event) {
                if choice == RecoveryChoice::Exit {
                    window.close_requested = true;
                }
                dismissed = true;
            }
        }
        let (width, height) = resources.button_dimensions();
        let label = resources.menu_text.get(MT_BTN_OK);
        let frame = self
            .frame
            .get_or_insert_with(|| notice_frame(&label, width, height));
        let events = frame.process_input(&self.input.as_widget_input());
        self.input.end_frame();
        if widget_bridge::find_activated(&events).is_some() {
            dismissed = true;
        }
        if dismissed {
            return true;
        }
        layout::enter_modal_gpu_phase(renderer);
        layout::dim_screen(renderer);
        layout::draw_fallback_panel(
            renderer,
            transform,
            &MenuRect {
                x: 35,
                y: 70,
                w: 570,
                h: 340,
            },
        );
        draw_diagnostic(
            renderer,
            resources,
            transform,
            &self.message,
            &mut self.scroll,
        );
        widget_bridge::draw_frame_buttons(renderer, resources, transform, frame);
        if let Some(cursor) = cursor {
            cursor.draw(renderer, &self.input);
        }
        renderer.present();
        false
    }
}

pub async fn open_with_recovery(
    context: &ApplicationContext,
    window: &mut GameWindow,
    renderer: &mut Renderer,
    resources: &IngameMenuResources,
    cursor: Option<&ModalCursor<'_>>,
) -> OpenedSaveStore {
    recover_attempt(
        context,
        window,
        renderer,
        resources,
        cursor,
        retry(|| SaveGameManager::open_for_context(context)),
    )
    .await
}

async fn recover_attempt(
    context: &ApplicationContext,
    window: &mut GameWindow,
    renderer: &mut Renderer,
    resources: &IngameMenuResources,
    cursor: Option<&ModalCursor<'_>>,
    mut attempt: Result<SaveGameManager, SaveStoreOpenError>,
) -> OpenedSaveStore {
    let mut dialog = None;
    loop {
        match attempt {
            Ok(store) => return OpenedSaveStore::Ready(store),
            Err(error) => {
                tracing::error!("{error}");
                let dialog = dialog.get_or_insert_with(|| {
                    let (width, height) = resources.button_dimensions();
                    let read_only = context
                        .format_port_text(PortTextKey::SaveRecoveryOpenReadOnly, &[])
                        .expect("save recovery read-only label is in the port catalogue");
                    let mut dialog = RecoveryDialog::new(
                        [
                            // No Retry token exists in the original menu table.
                            // TODO(i18n): add a translated recovery Retry action.
                            "Retry".to_string(),
                            read_only,
                            resources.menu_text.get(MT_BTN_QUIT_GAME),
                        ],
                        width,
                        height,
                    );
                    dialog.input.seed_mouse_from_window(
                        window,
                        MenuTransform::centered(
                            renderer.screen_width() as i32,
                            renderer.screen_height() as i32,
                        ),
                    );
                    dialog
                });
                match choose_recovery(context, window, renderer, resources, cursor, &error, dialog)
                    .await
                {
                    RecoveryChoice::Retry => {
                        attempt = retry(|| SaveGameManager::open_for_context(context));
                    }
                    RecoveryChoice::OpenReadOnly => {
                        attempt = retry(|| {
                            SaveGameManager::open_read_only_for_context(context, &error.detail)
                        });
                    }
                    RecoveryChoice::Cancel => return OpenedSaveStore::Cancelled,
                    RecoveryChoice::Exit => return OpenedSaveStore::ExitRequested,
                }
            }
        }
    }
}

/// Direct graphical launches have no menu renderer yet. Allocate UI resources
/// only on admission failure; headless callers use `try_open` and return errors.
pub async fn open_for_launch(
    context: &ApplicationContext,
    window: &mut GameWindow,
) -> Result<OpenedSaveStore, String> {
    let original_error = match try_open(context) {
        Ok(store) => return Ok(OpenedSaveStore::Ready(store)),
        Err(error) => error,
    };
    tracing::error!("{original_error}");
    let (mut renderer, resources, mut cursor) = launch_dialog_resources(context, window)
        .map_err(|error| format!("{original_error}; {error}"))?;
    Ok(recover_attempt(
        context,
        window,
        &mut renderer,
        &resources,
        Some(&ModalCursor::new(
            &mut cursor,
            robin_engine::engine::input::MOUSE_OPACITY_DEFAULT,
            0,
        )),
        Err(original_error),
    )
    .await)
}

fn launch_dialog_resources(
    context: &ApplicationContext,
    window: &mut GameWindow,
) -> Result<(Renderer, IngameMenuResources, crate::cursor::CursorRenderer), String> {
    let graphic_config = context.with_active_profile(|profile| profile.graphic_config.clone())?;
    let (width, height) = window.logical_size();
    let mut renderer = Renderer::new(
        window,
        width as u16,
        height as u16,
        graphic_config.scale_mode,
    );
    renderer.apply_upscale_config(&graphic_config);
    let mut resources = IngameMenuResources::new(
        &mut renderer,
        context.shipping()?,
        context.preparation_files()?.clone(),
    )
    .ok_or_else(|| "Warning dialog: Data/Interface/DEFAULT.RES unavailable".to_owned())?;
    let mut cursor = crate::cursor::CursorRenderer::new();
    cursor.init(&renderer);
    if !cursor.load_cursor(
        robin_engine::resource_ids::RHMOUSE_DEFAULT,
        &mut resources.res,
        &renderer,
    ) {
        tracing::warn!("Warning dialog: default cursor unavailable, using fallback arrow");
    }
    Ok((renderer, resources, cursor))
}

/// Display the same scrollable warning used by save recovery after a failed
/// menu launch. A window close remains an application close, not an OK click.
pub(crate) async fn show_launch_error(
    context: &ApplicationContext,
    window: &mut GameWindow,
    message: String,
) -> Result<(), String> {
    let (mut renderer, resources, mut cursor) = launch_dialog_resources(context, window)?;
    let cursor = ModalCursor::new(
        &mut cursor,
        robin_engine::engine::input::MOUSE_OPACITY_DEFAULT,
        0,
    );
    let mut notice = ErrorNotice::new(message);
    notice.input.seed_mouse_from_window(
        window,
        MenuTransform::centered(
            renderer.screen_width() as i32,
            renderer.screen_height() as i32,
        ),
    );
    while !window.close_requested {
        context.poll_leaderboard_receipts();
        if notice.tick(&mut ModalScreenIo {
            window,
            renderer: &mut renderer,
            resources: &resources,
            cursor: Some(&cursor),
        }) {
            break;
        }
        crate::window::sleep_ui_frame().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_and_notice_buttons_keep_pointer_state_across_frames() {
        use crate::gfx_types::GameEvent;
        let labels = ["Retry".into(), "Cancel".into(), "Quit".into()];
        for (mut frame, x) in [
            (recovery_frame(&labels, 100, 40), 80),
            (notice_frame("OK", 100, 40), 280),
        ] {
            let mut input = ModalInputState::new();
            let transform = MenuTransform::centered(640, 480);
            let trace = [
                GameEvent::MouseMove {
                    x,
                    y: 370,
                    xrel: 0,
                    yrel: 0,
                },
                GameEvent::MouseDown(x, 370, 1, 1),
                GameEvent::MouseUp(x, 370, 1),
            ];
            for (index, event) in trace.iter().enumerate() {
                input.update_from_event(event, transform);
                let events = frame.process_input(&input.as_widget_input());
                input.end_frame();
                assert_eq!(
                    widget_bridge::find_activated(&events),
                    if index == 2 { Some(0) } else { None }
                );
            }
            // A later press dragged off the button must not activate on release.
            for event in [
                GameEvent::MouseDown(x, 370, 1, 1),
                GameEvent::MouseMove {
                    x: 5,
                    y: 5,
                    xrel: 0,
                    yrel: 0,
                },
                GameEvent::MouseUp(5, 5, 1),
            ] {
                input.update_from_event(&event, transform);
                let events = frame.process_input(&input.as_widget_input());
                input.end_frame();
                assert_eq!(widget_bridge::find_activated(&events), None);
            }
        }
    }

    #[test]
    fn error_notice_retains_exact_backend_diagnostic_until_acknowledged() {
        let diagnostic = "save logically deleted; cleanup of Profile_007/Savegame_003.json pending: permission denied";
        let notice = ErrorNotice::new(diagnostic.into());
        assert_eq!(notice.message, diagnostic);
        assert!(
            notice.frame.is_none(),
            "runtime widgets are initialized on the first frame"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn stationary_pointer_retries_after_unreadable_index_until_external_repair() {
        use crate::gfx_types::GameEvent;
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("saves.json");
        // A directory at the index path is a deterministic read error even
        // when tests run as a privileged user.
        std::fs::create_dir(&index).unwrap();
        let mut dialog = RecoveryDialog::new(
            ["Retry".into(), "Open read-only".into(), "Quit".into()],
            100,
            40,
        );
        let transform = MenuTransform::centered(640, 480);
        assert_eq!(
            dialog.handle_events(
                &[GameEvent::MouseMove {
                    x: 80,
                    y: 370,
                    xrel: 0,
                    yrel: 0
                }],
                transform
            ),
            None
        );
        for _ in 0..2 {
            assert_eq!(
                dialog.handle_events(&[GameEvent::MouseDown(80, 370, 1, 1)], transform),
                None
            );
            assert_eq!(
                dialog.handle_events(&[GameEvent::MouseUp(80, 370, 1)], transform),
                Some(RecoveryChoice::Retry)
            );
            assert!(
                retry(|| SaveGameManager::load_index(directory.path().to_str().unwrap())).is_err()
            );
            assert!(index.is_dir());
            // The returned error starts another render frame in the SAME
            // dialog; neither real nor synthetic mouse motion is required.
            assert_eq!(dialog.handle_events(&[], transform), None);
        }
        std::fs::remove_dir(&index).unwrap();
        assert_eq!(
            dialog.handle_events(&[GameEvent::MouseDown(80, 370, 1, 1)], transform),
            None
        );
        assert_eq!(
            dialog.handle_events(&[GameEvent::MouseUp(80, 370, 1)], transform),
            Some(RecoveryChoice::Retry)
        );
        assert!(retry(|| SaveGameManager::load_index(directory.path().to_str().unwrap())).is_ok());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn retry_rebuilds_a_corrupt_index_instead_of_demanding_external_repair() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("saves.json");
        std::fs::write(&index, b"broken").unwrap();
        let manager =
            retry(|| SaveGameManager::load_index(directory.path().to_str().unwrap())).unwrap();
        assert_eq!(manager.count(), 0);
        let quarantined: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.starts_with(".quarantined-saves.json-"))
            .collect();
        assert_eq!(quarantined.len(), 1);
        assert_eq!(
            std::fs::read(directory.path().join(&quarantined[0])).unwrap(),
            b"broken"
        );
        let live: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
        assert_eq!(live["version"], crate::savegame::SAVE_INDEX_VERSION);
        assert_eq!(live["saves"].as_array().unwrap().len(), 0);
        assert_eq!(live["next_id"], 0);
        // Reopening the rebuilt index succeeds without another quarantine.
        assert_eq!(
            retry(|| SaveGameManager::load_index(directory.path().to_str().unwrap()))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn recovery_dialog_offers_retry_and_read_only() {
        use crate::gfx_types::{GameEvent, Keycode};
        let transform = MenuTransform::centered(640, 480);
        for (x, expected) in [
            (80, RecoveryChoice::Retry),
            (270, RecoveryChoice::OpenReadOnly),
            (460, RecoveryChoice::Exit),
        ] {
            let mut dialog = RecoveryDialog::new(
                ["Retry".into(), "Open read-only".into(), "Quit".into()],
                100,
                40,
            );
            assert_eq!(
                dialog.handle_events(
                    &[GameEvent::MouseMove {
                        x,
                        y: 370,
                        xrel: 0,
                        yrel: 0
                    }],
                    transform
                ),
                None
            );
            assert_eq!(
                dialog.handle_events(&[GameEvent::MouseDown(x, 370, 1, 1)], transform),
                None
            );
            assert_eq!(
                dialog.handle_events(&[GameEvent::MouseUp(x, 370, 1)], transform),
                Some(expected)
            );
        }
        let mut dialog = RecoveryDialog::new(
            ["Retry".into(), "Open read-only".into(), "Quit".into()],
            100,
            40,
        );
        assert_eq!(
            dialog.handle_events(
                &[GameEvent::KeyDown {
                    keycode: Keycode::Escape,
                    physical_key: None
                }],
                transform
            ),
            Some(RecoveryChoice::Cancel)
        );
    }

    #[test]
    fn cancel_and_window_close_are_distinct_from_retry() {
        use crate::gfx_types::{GameEvent, Keycode};
        assert_eq!(
            recovery_choice(&GameEvent::Quit),
            Some(RecoveryChoice::Exit)
        );
        assert_eq!(
            recovery_choice(&GameEvent::KeyDown {
                keycode: Keycode::Escape,
                physical_key: None
            }),
            Some(RecoveryChoice::Cancel)
        );
        assert_eq!(
            recovery_choice(&GameEvent::KeyDown {
                keycode: Keycode::Return,
                physical_key: None
            }),
            Some(RecoveryChoice::Retry)
        );
    }
}
