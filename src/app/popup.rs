use std::path::PathBuf;

use crate::app::state::RetainedScratchKey;
use crate::app::{App, Mode};
use crate::layout::PaneId;
use crate::pane::PaneLaunchEnv;
use crate::popup_size::{resolve_popup_geometry, PopupSize};
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PopupGeometry {
    pub width: Option<PopupSize>,
    pub height: Option<PopupSize>,
}

impl App {
    pub(crate) fn popup_runtime(&self) -> Option<&TerminalRuntime> {
        let terminal_id = &self.state.popup_pane.as_ref()?.terminal_id;
        self.terminal_runtimes.get(terminal_id)
    }

    pub(crate) fn popup_is_retained_scratch(&self) -> bool {
        self.state
            .popup_pane
            .as_ref()
            .is_some_and(|popup| popup.retained_key.is_some())
    }

    pub(crate) fn close_popup_pane(&mut self) -> bool {
        let Some(popup) = self.state.popup_pane.take() else {
            return false;
        };
        let was_retained_scratch = popup.retained_key.is_some();
        if self
            .state
            .selection
            .as_ref()
            .is_some_and(|selection| selection.pane_id == popup.pane_id)
        {
            self.state.clear_selection();
        }
        self.state
            .clear_copy_mode_for_removed_panes(std::iter::once(popup.pane_id));
        self.state
            .direct_attach_resize_locks
            .remove(&popup.terminal_id);
        self.state.terminals.remove(&popup.terminal_id);
        if let Some(runtime) = self.terminal_runtimes.remove(&popup.terminal_id) {
            runtime.shutdown();
        }
        if self.state.active.is_some() {
            self.state.settle_terminal_mode_after_focus();
        } else {
            self.state.mode = Mode::Navigate;
        }
        if was_retained_scratch {
            self.emit_active_session_surface_layout_updated();
        }
        self.render_dirty
            .store(true, std::sync::atomic::Ordering::Release);
        self.render_notify.notify_one();
        true
    }

    pub(crate) fn hide_retained_scratch(&mut self) -> bool {
        if !self.state.stash_visible_retained_scratch(true) {
            return false;
        }
        if self.state.active.is_some() {
            self.state.settle_terminal_mode_after_focus();
        } else {
            self.state.mode = Mode::Navigate;
        }
        self.emit_active_session_surface_layout_updated();
        self.render_dirty
            .store(true, std::sync::atomic::Ordering::Release);
        self.render_notify.notify_one();
        true
    }

    /// Hide a visible retained scratch before chrome UI takes over input.
    /// Preserves the chrome mode already set by the caller.
    pub(crate) fn hide_retained_scratch_for_chrome_mode(&mut self) -> bool {
        if !self.popup_is_retained_scratch() {
            return false;
        }
        if matches!(self.state.mode, Mode::Terminal | Mode::Prefix | Mode::Copy) {
            return false;
        }
        let mode = self.state.mode;
        if !self.state.stash_visible_retained_scratch(true) {
            return false;
        }
        self.state.mode = mode;
        self.emit_active_session_surface_layout_updated();
        self.render_dirty
            .store(true, std::sync::atomic::Ordering::Release);
        self.render_notify.notify_one();
        true
    }

    pub(crate) fn show_retained_scratch(
        &mut self,
        key: &RetainedScratchKey,
        geometry: PopupGeometry,
    ) -> bool {
        if self.state.popup_pane.is_some() {
            return false;
        }
        let Some(scratch) = self.state.retained_scratches.remove(key) else {
            return false;
        };
        if !self.state.terminals.contains_key(&scratch.terminal_id)
            || self.terminal_runtimes.get(&scratch.terminal_id).is_none()
        {
            self.state
                .direct_attach_resize_locks
                .remove(&scratch.terminal_id);
            self.state.terminals.remove(&scratch.terminal_id);
            if let Some(runtime) = self.terminal_runtimes.remove(&scratch.terminal_id) {
                runtime.shutdown();
            }
            return false;
        }
        let return_focus = self
            .state
            .active
            .and_then(|ws_idx| self.state.workspaces.get(ws_idx))
            .and_then(crate::workspace::Workspace::focused_pane_id);
        self.state.popup_pane = Some(crate::app::state::PopupPaneState {
            pane_id: scratch.pane_id,
            terminal_id: scratch.terminal_id,
            width: geometry.width,
            height: geometry.height,
            retained_key: Some(key.clone()),
            return_focus,
        });
        self.state.mode = Mode::Terminal;
        self.emit_active_session_surface_layout_updated();
        self.render_dirty
            .store(true, std::sync::atomic::Ordering::Release);
        self.render_notify.notify_one();
        true
    }

    pub(crate) fn clear_hidden_retained_scratch_for_pane(&mut self, pane_id: PaneId) -> bool {
        let key = self
            .state
            .retained_scratches
            .iter()
            .find_map(|(key, scratch)| (scratch.pane_id == pane_id).then(|| key.clone()));
        let Some(key) = key else {
            return false;
        };
        let Some(scratch) = self.state.retained_scratches.remove(&key) else {
            return false;
        };
        self.state
            .direct_attach_resize_locks
            .remove(&scratch.terminal_id);
        self.state.terminals.remove(&scratch.terminal_id);
        if let Some(runtime) = self.terminal_runtimes.remove(&scratch.terminal_id) {
            runtime.shutdown();
        }
        self.render_dirty
            .store(true, std::sync::atomic::Ordering::Release);
        self.render_notify.notify_one();
        true
    }

    pub(crate) fn try_route_paste_to_popup(&mut self, text: &str) -> bool {
        if self.state.popup_pane.is_none() {
            return false;
        }
        // One-shot popups always consume paste. A plugin tool covering a retained scratch owns
        // input while the scratch remains its live source.
        if self.popup_is_retained_scratch()
            && (self.state.mode != Mode::Terminal
                || self.state.retained_scratch_is_obscured_by_plugin_pane())
        {
            return false;
        }
        let Some(runtime) = self.popup_runtime() else {
            self.close_popup_pane();
            return true;
        };
        let _ = runtime.try_send_paste(text.to_owned());
        true
    }

    pub(crate) fn spawn_popup_shell_command(
        &mut self,
        command: &str,
        cwd: Option<PathBuf>,
        extra_env: Vec<(String, String)>,
        geometry: PopupGeometry,
    ) -> std::io::Result<()> {
        self.spawn_popup_command(
            cwd,
            extra_env,
            geometry,
            None,
            |pane_id, rows, cols, cwd, launch_env, app| {
                TerminalRuntime::spawn_shell_command(
                    pane_id,
                    rows,
                    cols,
                    cwd,
                    command,
                    launch_env,
                    crate::pane::AgentDetection::Disabled,
                    app.state.pane_scrollback_limit_bytes,
                    app.state.host_terminal_theme,
                    app.event_tx.clone(),
                    app.render_notify.clone(),
                    app.render_dirty.clone(),
                )
                .map(|runtime| (runtime, None))
            },
        )
    }

    pub(crate) fn spawn_popup_argv_command(
        &mut self,
        argv: &[String],
        cwd: Option<PathBuf>,
        extra_env: Vec<(String, String)>,
        geometry: PopupGeometry,
    ) -> std::io::Result<()> {
        self.spawn_popup_command(
            cwd,
            extra_env,
            geometry,
            None,
            |pane_id, rows, cols, cwd, launch_env, app| {
                TerminalRuntime::spawn_argv_command(
                    pane_id,
                    rows,
                    cols,
                    cwd,
                    argv,
                    launch_env,
                    crate::pane::AgentDetection::Disabled,
                    app.state.pane_scrollback_limit_bytes,
                    app.state.host_terminal_theme,
                    app.event_tx.clone(),
                    app.render_notify.clone(),
                    app.render_dirty.clone(),
                )
                .map(|runtime| (runtime, Some(argv.to_vec())))
            },
        )
    }

    pub(crate) fn spawn_retained_scratch_shell(
        &mut self,
        key: RetainedScratchKey,
        geometry: PopupGeometry,
    ) -> std::io::Result<()> {
        self.spawn_popup_command(
            None,
            Vec::new(),
            geometry,
            Some(key),
            |pane_id, rows, cols, cwd, launch_env, app| {
                TerminalRuntime::spawn(
                    pane_id,
                    rows,
                    cols,
                    cwd,
                    app.state.pane_scrollback_limit_bytes,
                    app.state.host_terminal_theme,
                    crate::pane::PaneShellConfig::new(
                        &app.state.default_shell,
                        app.state.shell_mode,
                    ),
                    launch_env,
                    app.event_tx.clone(),
                    app.render_notify.clone(),
                    app.render_dirty.clone(),
                )
                .map(|runtime| (runtime, None))
            },
        )
    }

    fn spawn_popup_command<F>(
        &mut self,
        cwd: Option<PathBuf>,
        extra_env: Vec<(String, String)>,
        geometry: PopupGeometry,
        retained_key: Option<RetainedScratchKey>,
        spawn: F,
    ) -> std::io::Result<()>
    where
        F: FnOnce(
            PaneId,
            u16,
            u16,
            PathBuf,
            &PaneLaunchEnv,
            &mut App,
        ) -> std::io::Result<(TerminalRuntime, Option<Vec<String>>)>,
    {
        if self.state.popup_pane.is_some() {
            return Err(std::io::Error::other("popup already open"));
        }
        let Some(ws_idx) = self.state.active else {
            return Err(std::io::Error::other("no active workspace"));
        };
        let ws = self
            .state
            .workspaces
            .get(ws_idx)
            .ok_or_else(|| std::io::Error::other("active workspace disappeared"))?;
        let active_tab = ws
            .active_tab()
            .ok_or_else(|| std::io::Error::other("active tab disappeared"))?;
        let focused_pane = ws
            .focused_pane_id()
            .ok_or_else(|| std::io::Error::other("active tab has no focused pane"))?;
        let cwd = cwd.or_else(|| {
            active_tab.cwd_for_pane(focused_pane, &self.state.terminals, &self.terminal_runtimes)
        });
        let cwd = cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()));
        let pane_id = PaneId::alloc();
        let terminal_id = TerminalId::alloc();
        let launch_env = PaneLaunchEnv::from_extra(extra_env).without_pane_identity();
        let terminal_area = if self.state.view.terminal_area.width >= 4
            && self.state.view.terminal_area.height >= 4
        {
            self.state.view.terminal_area
        } else {
            let (estimated_rows, estimated_cols) = self.state.estimate_pane_size();
            ratatui::layout::Rect::new(0, 0, estimated_cols, estimated_rows)
        };
        let Some(resolved_geometry) =
            resolve_popup_geometry(geometry.width, geometry.height, terminal_area)
        else {
            return Err(std::io::Error::other("terminal area too small for popup"));
        };
        let rows = resolved_geometry.inner.height;
        let cols = resolved_geometry.inner.width;
        let (runtime, launch_argv) = spawn(pane_id, rows, cols, cwd.clone(), &launch_env, self)?;
        let terminal = match launch_argv {
            Some(argv) => TerminalState::new(terminal_id.clone(), cwd).with_launch_argv(argv),
            None => TerminalState::new(terminal_id.clone(), cwd),
        };
        self.terminal_runtimes.insert(terminal_id.clone(), runtime);
        self.state.terminals.insert(terminal_id.clone(), terminal);
        let return_focus = retained_key.as_ref().map(|_| focused_pane);
        let is_retained_scratch = retained_key.is_some();
        self.state.popup_pane = Some(crate::app::state::PopupPaneState {
            pane_id,
            terminal_id,
            width: geometry.width,
            height: geometry.height,
            retained_key,
            return_focus,
        });
        self.state.mode = Mode::Terminal;
        if is_retained_scratch {
            self.emit_active_session_surface_layout_updated();
        }
        Ok(())
    }

    fn emit_active_session_surface_layout_updated(&mut self) {
        self.state.pending_session_surface_layout_update = false;
        let Some(ws_idx) = self.state.active else {
            return;
        };
        let Some(tab_idx) = self
            .state
            .workspaces
            .get(ws_idx)
            .map(|workspace| workspace.active_tab_index())
        else {
            return;
        };
        self.emit_layout_updated_event(ws_idx, tab_idx);
    }

    pub(crate) fn drain_pending_session_surface_layout_update(&mut self) {
        if !std::mem::take(&mut self.state.pending_session_surface_layout_update) {
            return;
        }
        let Some(ws_idx) = self.state.active else {
            return;
        };
        let Some(tab_idx) = self
            .state
            .workspaces
            .get(ws_idx)
            .map(|workspace| workspace.active_tab_index())
        else {
            return;
        };
        self.emit_layout_updated_event(ws_idx, tab_idx);
    }
}

#[cfg(test)]
impl App {
    pub(crate) fn install_test_popup_runtime(
        &mut self,
        runtime: TerminalRuntime,
    ) -> (PaneId, TerminalId) {
        let pane_id = PaneId::alloc();
        let terminal_id = TerminalId::alloc();
        self.terminal_runtimes.insert(terminal_id.clone(), runtime);
        self.state.terminals.insert(
            terminal_id.clone(),
            TerminalState::new(terminal_id.clone(), PathBuf::from("/popup")),
        );
        self.state.popup_pane = Some(crate::app::state::PopupPaneState {
            pane_id,
            terminal_id: terminal_id.clone(),
            width: None,
            height: None,
            retained_key: None,
            return_focus: None,
        });
        (pane_id, terminal_id)
    }

    pub(crate) fn mark_test_popup_retained(
        &mut self,
        key: RetainedScratchKey,
        return_focus: Option<PaneId>,
    ) {
        let popup = self.state.popup_pane.as_mut().expect("test popup");
        popup.retained_key = Some(key);
        popup.return_focus = return_focus;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_popup() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("popup")];
        app.state.active = Some(0);
        app.state.selected = 0;
        let root_terminal_id = app.state.workspaces[0].tabs[0]
            .panes
            .get(&app.state.workspaces[0].tabs[0].root_pane)
            .unwrap()
            .attached_terminal_id
            .clone();
        app.state.terminals.insert(
            root_terminal_id.clone(),
            TerminalState::new(root_terminal_id, PathBuf::from("/workspace")),
        );
        let terminal_id = TerminalId::alloc();
        app.state.terminals.insert(
            terminal_id.clone(),
            TerminalState::new(terminal_id.clone(), PathBuf::from("/popup")),
        );
        app.state.popup_pane = Some(crate::app::state::PopupPaneState {
            pane_id: PaneId::alloc(),
            terminal_id,
            width: None,
            height: None,
            retained_key: None,
            return_focus: None,
        });
        app
    }

    #[test]
    fn close_popup_uses_terminal_mode_with_active_workspace() {
        let mut app = app_with_popup();
        app.state.mode = Mode::Navigate;

        assert!(app.close_popup_pane());

        assert_eq!(app.state.mode, Mode::Terminal);
    }

    #[test]
    fn close_popup_preserves_copy_mode_entered_behind_popup() {
        let mut app = app_with_popup();
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        app.state.copy_mode = Some(crate::app::state::CopyModeState {
            pane_id,
            cursor_row: 2,
            cursor_col: 4,
            entry_offset_from_bottom: 0,
            selection: None,
            search: Default::default(),
        });
        app.state.mode = Mode::Copy;

        assert!(app.close_popup_pane());

        assert_eq!(app.state.mode, Mode::Copy);
        let copy_mode = app.state.copy_mode.as_ref().expect("copy mode");
        assert_eq!((copy_mode.cursor_row, copy_mode.cursor_col), (2, 4));
    }

    #[test]
    fn close_popup_clears_copy_mode_targeting_popup_pane() {
        let mut app = app_with_popup();
        let popup_pane_id = app.state.popup_pane.as_ref().unwrap().pane_id;
        app.state.copy_mode = Some(crate::app::state::CopyModeState {
            pane_id: popup_pane_id,
            cursor_row: 1,
            cursor_col: 2,
            entry_offset_from_bottom: 0,
            selection: None,
            search: Default::default(),
        });
        app.state.mode = Mode::Copy;

        assert!(app.close_popup_pane());

        assert!(app.state.copy_mode.is_none());
        assert_eq!(app.state.mode, Mode::Terminal);
        app.state.assert_invariants_for_test();
    }

    #[test]
    fn close_popup_uses_navigate_mode_without_active_workspace() {
        let mut app = app_with_popup();
        app.state.workspaces.clear();
        app.state.active = None;
        app.state.mode = Mode::Navigate;

        assert!(app.close_popup_pane());

        assert_eq!(app.state.mode, Mode::Navigate);
    }

    #[test]
    fn close_popup_clears_direct_attach_resize_lock() {
        let mut app = app_with_popup();
        let terminal_id = app.state.popup_pane.as_ref().unwrap().terminal_id.clone();
        app.state
            .direct_attach_resize_locks
            .insert(terminal_id.clone());

        assert!(app.close_popup_pane());

        assert!(!app.state.direct_attach_resize_locks.contains(&terminal_id));
    }

    #[test]
    fn popup_survives_background_workspace_removal() {
        let mut app = app_with_popup();
        app.state.workspaces.clear();
        app.state.active = None;

        app.state.assert_invariants_for_test();

        assert!(app.state.popup_pane.is_some());
    }

    fn retained_key(app: &App, action_id: &str) -> RetainedScratchKey {
        RetainedScratchKey {
            workspace_id: app.state.workspaces[0].id.clone(),
            plugin_id: "test.floax".into(),
            action_id: action_id.into(),
        }
    }

    #[tokio::test]
    async fn retained_scratch_hide_and_show_keeps_terminal_runtime_and_identity() {
        let mut app = app_with_popup();
        let (runtime, mut input_rx) = TerminalRuntime::test_with_channel_and_scrollback_bytes(
            80,
            24,
            4096,
            b"floax retained marker\r\n",
            8,
        );
        let retained_screen = runtime.visible_text();
        let (pane_id, terminal_id) = app.install_test_popup_runtime(runtime);
        let key = retained_key(&app, "toggle");
        app.mark_test_popup_retained(key.clone(), None);

        assert!(app.hide_retained_scratch());
        assert!(app.state.popup_pane.is_none());
        let hidden = app
            .state
            .retained_scratches
            .get(&key)
            .expect("hidden scratch");
        assert_eq!(
            (hidden.pane_id, &hidden.terminal_id),
            (pane_id, &terminal_id)
        );
        app.terminal_runtimes
            .get(&terminal_id)
            .expect("retained runtime")
            .try_send_bytes(bytes::Bytes::from_static(b"retained"))
            .unwrap();
        assert_eq!(input_rx.try_recv().unwrap().as_ref(), b"retained");

        let geometry = PopupGeometry {
            width: Some(PopupSize::Percent(80)),
            height: Some(PopupSize::Percent(80)),
        };
        assert!(app.show_retained_scratch(&key, geometry));
        let shown = app.state.popup_pane.as_ref().expect("shown scratch");
        assert_eq!(shown.pane_id, pane_id);
        assert_eq!(shown.terminal_id, terminal_id);
        assert_eq!(app.popup_runtime().unwrap().visible_text(), retained_screen);
        assert_eq!(
            (shown.width, shown.height),
            (geometry.width, geometry.height)
        );
    }

    #[test]
    fn retained_scratch_state_satisfies_app_identity_invariants_when_hidden() {
        let mut app = app_with_popup();
        let key = retained_key(&app, "invariants");
        app.state.popup_pane.as_mut().unwrap().retained_key = Some(key);

        app.state.assert_invariants_for_test();
        assert!(app.hide_retained_scratch());
        app.state.assert_invariants_for_test();
    }

    #[test]
    fn closing_workspace_clears_its_hidden_retained_scratch() {
        let mut app = app_with_popup();
        let key = retained_key(&app, "workspace-close");
        let terminal_id = app.state.popup_pane.as_ref().unwrap().terminal_id.clone();
        app.state.popup_pane.as_mut().unwrap().retained_key = Some(key);
        assert!(app.hide_retained_scratch());

        app.state.close_selected_workspace();

        assert!(app.state.retained_scratches.is_empty());
        assert!(!app.state.terminals.contains_key(&terminal_id));
        assert!(app.state.terminal_runtime_shutdowns.contains(&terminal_id));
    }

    #[test]
    fn retained_scratch_hide_keeps_focus_after_navigation_underneath() {
        let mut app = app_with_popup();
        let root_pane = app.state.workspaces[0].focused_pane_id().unwrap();
        let other_pane = app.state.workspaces[0].test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces[0].tabs[0].layout.focus_pane(root_pane);
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(root_pane));

        let key = retained_key(&app, "focus");
        app.state.popup_pane.as_mut().unwrap().retained_key = Some(key);
        app.state.popup_pane.as_mut().unwrap().return_focus = Some(root_pane);

        assert!(app.state.focus_pane_in_workspace(0, other_pane));
        assert_eq!(
            app.state.popup_pane.as_ref().unwrap().return_focus,
            Some(other_pane)
        );

        assert!(app.hide_retained_scratch());
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(other_pane));
    }

    #[test]
    fn retained_scratch_hide_restores_recorded_focus_when_unchanged() {
        let mut app = app_with_popup();
        let root_pane = app.state.workspaces[0].focused_pane_id().unwrap();
        let key = retained_key(&app, "focus-unchanged");
        app.state.popup_pane.as_mut().unwrap().retained_key = Some(key);
        app.state.popup_pane.as_mut().unwrap().return_focus = Some(root_pane);

        assert!(app.hide_retained_scratch());
        assert_eq!(app.state.workspaces[0].focused_pane_id(), Some(root_pane));
    }

    #[tokio::test]
    async fn retained_scratch_stays_visible_as_copy_mode_target_but_hides_for_chrome() {
        let mut app = app_with_popup();
        let original = app.state.popup_pane.take().expect("placeholder popup");
        app.state.terminals.remove(&original.terminal_id);
        let (runtime, _input_rx) = TerminalRuntime::test_with_channel(80, 24);
        let (pane_id, _terminal_id) = app.install_test_popup_runtime(runtime);
        let key = retained_key(&app, "copy");
        app.mark_test_popup_retained(key.clone(), None);
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);

        app.state.enter_copy_mode(&app.terminal_runtimes);

        assert_eq!(app.state.mode, Mode::Copy);
        assert_eq!(
            app.state.copy_mode.as_ref().map(|copy| copy.pane_id),
            Some(pane_id)
        );
        assert!(app.state.popup_pane.is_some());
        assert!(!app.hide_retained_scratch_for_chrome_mode());

        app.state.mode = Mode::Settings;
        assert!(app.hide_retained_scratch_for_chrome_mode());
        assert!(app.state.popup_pane.is_none());
        assert!(app.state.retained_scratches.contains_key(&key));
    }

    #[test]
    fn retained_scratch_hides_before_chrome_mode_without_rewinding_mode() {
        let mut app = app_with_popup();
        let key = retained_key(&app, "chrome");
        app.state.popup_pane.as_mut().unwrap().retained_key = Some(key.clone());
        app.state.mode = Mode::Settings;

        assert!(app.hide_retained_scratch_for_chrome_mode());
        assert!(app.state.popup_pane.is_none());
        assert!(app.state.retained_scratches.contains_key(&key));
        assert_eq!(app.state.mode, Mode::Settings);
    }

    #[test]
    fn hiding_retained_scratch_clears_copy_mode_on_scratch_pane() {
        let mut app = app_with_popup();
        let key = retained_key(&app, "copy-clear");
        let popup_pane_id = app.state.popup_pane.as_ref().unwrap().pane_id;
        app.state.popup_pane.as_mut().unwrap().retained_key = Some(key);
        app.state.copy_mode = Some(crate::app::state::CopyModeState {
            pane_id: popup_pane_id,
            cursor_row: 0,
            cursor_col: 0,
            entry_offset_from_bottom: 0,
            selection: None,
            search: Default::default(),
        });
        app.state.mode = Mode::Copy;

        assert!(app.hide_retained_scratch());

        assert!(app.state.copy_mode.is_none());
        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(app.state.popup_pane.is_none());
    }

    #[test]
    fn workspace_switch_hides_retained_scratch_without_destroying_terminal() {
        let mut app = app_with_popup();
        let key = retained_key(&app, "workspace");
        app.state.popup_pane.as_mut().unwrap().retained_key = Some(key.clone());
        let terminal_id = app.state.popup_pane.as_ref().unwrap().terminal_id.clone();
        app.state
            .workspaces
            .push(crate::workspace::Workspace::test_new("other"));

        app.state.switch_workspace(1);

        assert!(app.state.popup_pane.is_none());
        assert_eq!(
            app.state
                .retained_scratches
                .get(&key)
                .map(|scratch| &scratch.terminal_id),
            Some(&terminal_id)
        );
        assert!(app.state.terminals.contains_key(&terminal_id));
    }

    #[tokio::test]
    async fn hidden_retained_scratch_exit_clears_only_its_workspace_owner_slot() {
        let mut app = app_with_popup();
        let (runtime, _input_rx) = TerminalRuntime::test_with_channel(80, 24);
        let (pane_id, terminal_id) = app.install_test_popup_runtime(runtime);
        let key = retained_key(&app, "exit");
        app.mark_test_popup_retained(key.clone(), None);
        assert!(app.hide_retained_scratch());

        assert!(app.clear_hidden_retained_scratch_for_pane(pane_id));
        assert!(!app.state.retained_scratches.contains_key(&key));
        assert!(!app.state.terminals.contains_key(&terminal_id));
        assert!(app.terminal_runtimes.get(&terminal_id).is_none());
    }

    #[test]
    fn popup_close_api_closes_only_active_popup() {
        let mut app = app_with_popup();
        let close = || crate::api::schema::Request {
            id: "close-popup".into(),
            method: crate::api::schema::Method::PopupClose(
                crate::api::schema::EmptyParams::default(),
            ),
        };

        let response = app.handle_api_request(close());
        let response: crate::api::schema::SuccessResponse =
            serde_json::from_str(&response).unwrap();
        assert_eq!(response.result, crate::api::schema::ResponseResult::Ok {});

        let response = app.handle_api_request(close());
        let response: crate::api::schema::ErrorResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(response.error.code, "popup_not_open");
    }
}
