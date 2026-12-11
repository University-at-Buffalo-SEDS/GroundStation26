//! Per-board SD file streams.

use super::*;

impl BoardStream {
    pub(super) async fn open(
        manager: &Manager,
        router: Arc<Router>,
        board: Board,
        gate: &Gate,
        cancel: &AtomicBool,
    ) -> Result<Self, StreamError> {
        Self::open_peer(
            manager,
            router,
            board.sender_id(),
            SD_FILE_STREAM_PORT,
            gate,
            cancel,
        )
        .await
    }

    /// A stream to any SD file service (a board on 4511, the RRLS relay
    /// outbox on `relay::RELAY_STREAM_PORT`).
    pub(super) async fn open_peer(
        manager: &Manager,
        router: Arc<Router>,
        host: &'static str,
        service_port: u16,
        gate: &Gate,
        cancel: &AtomicBool,
    ) -> Result<Self, StreamError> {
        if router.resolve_hostname(host).is_none() {
            return Err(StreamError::Other(format!(
                "{host} is not present in the SEDSnet address book"
            )));
        }
        let (tx, rx) = mpsc::unbounded_channel::<OwnedEvent>();
        let mut port = 0;
        for _ in 0..8 {
            let candidate = manager.next_source_port();
            let tx = tx.clone();
            if router
                .bind_p2p_stream_port(candidate, move |event| {
                    tx.send(OwnedEvent {
                        kind: event.kind,
                        stream_id: event.stream_id,
                        peer: event.peer_hostname.to_string(),
                        payload: event.payload.to_vec(),
                    })
                    .map_err(|_| sedsnet::TelemetryError::HandlerError("SD stream receiver closed"))
                })
                .is_ok()
            {
                port = candidate;
                break;
            }
        }
        if port == 0 {
            return Err(StreamError::Other("no free SD download source port".into()));
        }
        let stream = match router.open_p2p_stream_to_hostname(host, service_port, port) {
            Ok(stream) => stream,
            Err(err) => {
                router.clear_p2p_stream_port(port);
                return Err(StreamError::Other(format!(
                    "failed to open SD stream to {host}: {err}"
                )));
            }
        };
        let mut this = Self {
            router,
            board: host,
            port,
            stream,
            rx,
            open: true,
            xfer: NEXT_XFER.fetch_add(97, Ordering::Relaxed),
            unanswered_cancels: 0,
        };
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            let event = this.next_event(deadline, gate, cancel).await?;
            match event.kind {
                P2pStreamEventKind::Connected => return Ok(this),
                P2pStreamEventKind::Closed | P2pStreamEventKind::Reset => {
                    this.open = false;
                    return Err(StreamError::Other(format!(
                        "{host} refused the SD stream (not in Idle/Landed/Recovery, or firmware without SD download)"
                    )));
                }
                _ => {}
            }
        }
    }

    /// Next event for this stream, honouring the deadline, the state gate and
    /// cancellation at least every 100 ms.
    pub(super) async fn next_event(
        &mut self,
        deadline: Instant,
        gate: &Gate,
        cancel: &AtomicBool,
    ) -> Result<OwnedEvent, StreamError> {
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(StreamError::Cancelled);
            }
            if let Some(reason) = gate() {
                return Err(StreamError::Gate(reason));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(StreamError::Other(format!(
                    "timed out waiting for {}",
                    self.board
                )));
            }
            let wait = (deadline - now).min(GATE_POLL);
            match tokio::time::timeout(wait, self.rx.recv()).await {
                Ok(Some(event)) if event.stream_id == self.stream && event.peer == self.board => {
                    return Ok(event);
                }
                Ok(Some(_)) | Err(_) => {}
                Ok(None) => return Err(StreamError::Other("SD stream channel closed".into())),
            }
        }
    }

    pub(super) async fn next_frame(
        &mut self,
        deadline: Instant,
        gate: &Gate,
        cancel: &AtomicBool,
    ) -> Result<Frame, StreamError> {
        loop {
            let event = self.next_event(deadline, gate, cancel).await?;
            match event.kind {
                P2pStreamEventKind::Data => {
                    self.note_answer(&event.payload);
                    if let Some(frame) = decode_frame(&event.payload) {
                        return Ok(frame);
                    }
                }
                P2pStreamEventKind::Closed | P2pStreamEventKind::Reset => {
                    self.open = false;
                    return Err(StreamError::Other(format!(
                        "{} closed the SD stream (state change or reboot)",
                        self.board
                    )));
                }
                _ => {}
            }
        }
    }

    /// A new transfer id (1..255), never the previous one on this stream.
    pub(super) fn next_xfer(&mut self) -> u8 {
        self.xfer = self.xfer.wrapping_add(1).max(1);
        self.xfer
    }

    /// The next DATA payload within `wait`; `None` when nothing arrived.
    /// A closed or reset stream is an error.
    pub(super) async fn recv(&mut self, wait: Duration) -> Result<Option<Vec<u8>>, StreamError> {
        let deadline = Instant::now() + wait;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            match tokio::time::timeout(deadline - now, self.rx.recv()).await {
                Ok(Some(event)) if event.stream_id == self.stream && event.peer == self.board => {
                    match event.kind {
                        P2pStreamEventKind::Data => {
                            self.note_answer(&event.payload);
                            return Ok(Some(event.payload));
                        }
                        P2pStreamEventKind::Closed | P2pStreamEventKind::Reset => {
                            self.open = false;
                            return Err(StreamError::Other(format!(
                                "{} closed the SD stream (state change or reboot)",
                                self.board
                            )));
                        }
                        _ => {}
                    }
                }
                Ok(Some(_)) => {}
                Err(_) => return Ok(None),
                Ok(None) => return Err(StreamError::Other("SD stream channel closed".into())),
            }
        }
    }

    pub(super) fn send(&mut self, payload: &[u8]) -> Result<(), StreamError> {
        self.router
            .send_p2p_stream(self.stream, payload)
            .map_err(|err| {
                StreamError::Other(format!("SD stream send to {} failed: {err}", self.board))
            })?;
        if payload == [OP_CANCEL] {
            self.unanswered_cancels += 1;
        }
        Ok(())
    }

    pub(super) fn note_answer(&mut self, payload: &[u8]) {
        if matches!(payload, [b, _] if *b == OP_CANCEL | RESPONSE_FLAG) {
            self.unanswered_cancels = self.unanswered_cancels.saturating_sub(1);
        }
    }

    /// Waits (until `deadline` at most) for the board to answer every CANCEL
    /// sent on this stream. The SDK does not keep two sends on one stream in
    /// order: a frame refused by a busy side is queued for retry and the next
    /// one can go out ahead of it. A request that must reach the board after
    /// a CANCEL is sent only once the CANCEL has been answered.
    pub(super) async fn settle_cancels(
        &mut self,
        deadline: Instant,
        gate: &Gate,
        cancel: &AtomicBool,
    ) -> Result<(), StreamError> {
        while self.unanswered_cancels > 0 {
            match self.next_frame(deadline, gate, cancel).await {
                Ok(_) => {}
                Err(StreamError::Other(e)) if e.starts_with("timed out") => {
                    // An answer lost on the link: carry on as before.
                    self.unanswered_cancels = 0;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Clean close: CANCEL drops any queued answer on the board, then FIN.
    pub(super) fn finish(mut self, abort: bool) {
        if self.open {
            let _ = self.router.send_p2p_stream(self.stream, &[OP_CANCEL]);
            if abort {
                let _ = self.router.reset_p2p_stream(self.stream);
            } else {
                let _ = self.router.close_p2p_stream(self.stream);
            }
            self.open = false;
        }
        self.router.clear_p2p_stream_port(self.port);
    }
}
impl Drop for BoardStream {
    fn drop(&mut self) {
        if self.open {
            let _ = self.router.reset_p2p_stream(self.stream);
            self.router.clear_p2p_stream_port(self.port);
        }
    }
}
pub(super) async fn list_on_stream(
    stream: &mut BoardStream,
    board: Board,
    gate: &Gate,
    cancel: &AtomicBool,
) -> Result<Vec<RemoteFile>, StreamError> {
    list_dirs(
        stream,
        directories(board),
        board == Board::FlightComputer,
        gate,
        cancel,
    )
    .await
}
pub(super) async fn list_dirs(
    stream: &mut BoardStream,
    dirs: &[&str],
    fc_names_only: bool,
    gate: &Gate,
    cancel: &AtomicBool,
) -> Result<Vec<RemoteFile>, StreamError> {
    let mut files = Vec::new();
    for (dir, dir_name) in dirs.iter().enumerate() {
        // The FC lists only `irec*.csv`; anything else is ignored.
        let keep = |name: &str| {
            !fc_names_only
                || crate::recording_store::board_sd::classify_name(name)
                    .is_some_and(|(b, _)| b == "FC")
        };
        match list_dir(stream, dir as u8, dir_name, keep, gate, cancel).await? {
            Some(entries) => files.extend(entries),
            None => return Err(StreamError::Other(status_text(STATUS_BAD_MESSAGE).into())),
        }
    }
    Ok(files)
}
