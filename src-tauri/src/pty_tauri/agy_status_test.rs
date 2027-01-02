use super::*;

impl PtyState {
    pub(crate) fn add_test_pty_slot(
        &self,
        pane_id: &str,
        session_id: &str,
    ) -> (
        Arc<AtomicBool>,
        Arc<parking_lot::Mutex<kaya_core::pty::agy_status::AgyDisplay>>,
    ) {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let writer = Arc::new(parking_lot::Mutex::new(pair.master.take_writer().unwrap()));
        let alive = Arc::new(AtomicBool::new(true));
        let agy_display = Arc::new(parking_lot::Mutex::new(Default::default()));
        self.sessions.lock().push(PtyEntry {
            launch: None,
            session: kaya_core::pty::PtySession {
                id: session_id.into(),
                master: pair.master,
                writer,
                alive: alive.clone(),
            },
            agy_display: agy_display.clone(),
            tab_id: Some(pane_id.into()),
            scrollback_enabled: Arc::new(AtomicBool::new(false)),
            child: parking_lot::Mutex::new(None),
            zdotdir: parking_lot::Mutex::new(None),
            domain: kaya_core::pty::PaneWriteDomain::new(),
            hosted_shell_pid: None,
            hosted_pane_id: None,
            #[cfg(unix)]
            hosted_fg_fd: None,
        });
        (alive, agy_display)
    }
}
