//! Opening and fetching files, ranged reads and board hashes.

use super::*;

/// Sends OPEN until the board answers it (retrying lost requests, waiting
/// while it is busy). `END` comes back as an answer, other refusals as errors.
pub(super) async fn send_open(
    stream: &mut BoardStream,
    req: &TransferRequest,
    offset: u64,
    length: u64,
    rate: u64,
    gate: &Gate,
    cancel: &AtomicBool,
) -> Result<xfer::OpenAnswer, StreamError> {
    let offset32 =
        u32::try_from(offset).map_err(|_| "file offset exceeds protocol limit".to_string())?;
    let length32 = u32::try_from(length).map_err(|_| "range exceeds protocol limit".to_string())?;
    let mut attempts = 0u32;
    let mut busy = 0u32;
    loop {
        let open = xfer::Open {
            xfer: stream.next_xfer(),
            dir: req.dir,
            flags: xfer::OPEN_SDX | if req.profile.zstd { xfer::OPEN_ZSTD } else { 0 },
            offset: offset32,
            length: length32,
            rate: xfer::rate_units(rate),
            msg: req.profile.msg,
            window: req.profile.window,
            block_kib: BLOCK_KIB,
            name: req.name.clone(),
        };
        stream.send(&open.encode())?;
        let deadline = Instant::now() + timing::OPEN_RETRY;
        let answer = loop {
            match stream.next_frame(deadline, gate, cancel).await {
                Ok(Frame::Open(a)) if a.xfer == open.xfer || a.status != STATUS_OK => {
                    break Some(a);
                }
                Ok(_) => {}
                Err(StreamError::Other(e)) if e.starts_with("timed out") => break None,
                Err(e) => return Err(e),
            }
        };
        let Some(answer) = answer else {
            attempts += 1;
            if attempts > MAX_RETRIES {
                return Err(StreamError::Other(format!(
                    "timed out waiting for {} to open {}",
                    stream.board, req.name
                )));
            }
            continue;
        };
        match answer.status {
            STATUS_OK | STATUS_END => return Ok(answer),
            STATUS_BUSY => {
                busy += 1;
                if busy > 400 {
                    return Err(StreamError::Other("board stayed busy".into()));
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            STATUS_BAD_STATE => {
                return Err(StreamError::Gate(status_text(STATUS_BAD_STATE).into()));
            }
            other => return Err(StreamError::Other(status_text(other).into())),
        }
    }
}
/// One streamed range read: OPEN, then verified raw bytes in file order.
/// Pauses (the gate) send rate 0 and hold the transfer for up to
/// [`PAUSE_HOLD`]; nothing is handed out while paused. Gaps are acknowledged
/// selectively, stalls and bad blocks re-OPEN from the committed offset.
pub(crate) struct Fetch<'a> {
    pub(super) stream: &'a mut BoardStream,
    pub(super) req: &'a TransferRequest,
    pub(super) gate: &'a Gate,
    pub(super) cancel: &'a AtomicBool,
    pub(super) rx: xfer::Receiver,
    /// The file size at the latest OPEN.
    pub size: u64,
    pub(super) rate: u64,
    pub(super) window: u8,
    pub(super) losses: u32,
    pub(super) new_since_ack: u32,
    pub(super) dup_since_ack: bool,
    pub(super) last_ack: Instant,
    pub(super) last_rate_check: Instant,
    pub(super) last_fresh: Instant,
    pub(super) stalls: u32,
    pub(super) paused: Option<(Instant, String)>,
    pub(super) failed: Option<StreamError>,
    pub(super) final_acked: bool,
    /// The gate is polled every [`GATE_POLL`] (it may read files).
    pub(super) gate_at: Option<Instant>,
    pub(super) gate_reason: Option<String>,
}
impl<'a> Fetch<'a> {
    /// Opens `[offset, offset + length)` (`length` 0: to the end of the
    /// file). `None` when `offset` is the end of the file.
    pub(crate) async fn open(
        stream: &'a mut BoardStream,
        req: &'a TransferRequest,
        offset: u64,
        length: u64,
        gate: &'a Gate,
        cancel: &'a AtomicBool,
    ) -> Result<Option<Fetch<'a>>, StreamError> {
        let rate = req.rate(0);
        let answer = send_open(stream, req, offset, length, rate, gate, cancel).await?;
        if answer.status == STATUS_END {
            return Ok(None);
        }
        let start = u64::from(answer.offset);
        let now = Instant::now();
        Ok(Some(Self {
            rx: xfer::Receiver::new(answer.xfer, start, start + u64::from(answer.length)),
            stream,
            req,
            gate,
            cancel,
            size: u64::from(answer.size),
            rate,
            window: req.profile.window,
            losses: 0,
            new_since_ack: 0,
            dup_since_ack: false,
            last_ack: now,
            last_rate_check: now,
            last_fresh: now,
            stalls: 0,
            paused: None,
            failed: None,
            final_acked: false,
            gate_at: None,
            gate_reason: None,
        }))
    }

    pub(super) fn send_ack(&mut self) -> Result<(), StreamError> {
        let rate = if self.paused.is_some() {
            0
        } else {
            xfer::rate_units(self.rate)
        };
        let ack = self.rx.ack(rate, self.window);
        self.stream.send(&ack.encode())?;
        self.last_ack = Instant::now();
        self.new_since_ack = 0;
        self.dup_since_ack = false;
        Ok(())
    }

    /// OPEN again at the committed offset (same range end); verified blocks
    /// already held are kept.
    pub(super) async fn reopen(&mut self) -> Result<(), StreamError> {
        let at = self.rx.committed;
        let length = self.rx.range_end - at;
        let answer = send_open(
            self.stream,
            self.req,
            at,
            length,
            self.rate,
            self.gate,
            self.cancel,
        )
        .await?;
        let end = if answer.status == STATUS_END {
            at
        } else {
            u64::from(answer.offset) + u64::from(answer.length)
        };
        self.rx.restart(answer.xfer, end.min(self.rx.range_end));
        self.size = u64::from(answer.size);
        self.last_fresh = Instant::now();
        self.last_ack = Instant::now();
        Ok(())
    }

    /// The next verified bytes, in order; `None` at the end of the range.
    pub(crate) async fn next(&mut self) -> Result<Option<Vec<u8>>, StreamError> {
        loop {
            if self.failed.is_some() {
                // Hand out what is verified before reporting the stop.
                if let Some(bytes) = self.rx.take_ready() {
                    return Ok(Some(bytes));
                }
                return Err(self.failed.take().expect("failure"));
            }
            if self.cancel.load(Ordering::Acquire) {
                let _ = self.stream.send(&[OP_CANCEL]);
                self.failed = Some(StreamError::Cancelled);
                continue;
            }
            let now = Instant::now();
            if self
                .gate_at
                .is_none_or(|at| now.duration_since(at) >= GATE_POLL)
            {
                self.gate_at = Some(now);
                self.gate_reason = (self.gate)();
            }
            match (self.gate_reason.clone(), self.paused.as_ref()) {
                (Some(reason), None) => {
                    self.paused = Some((now, reason.clone()));
                    self.send_ack()?;
                    if let Some(hook) = &self.req.on_pause {
                        hook(Some(&reason));
                    }
                }
                (Some(reason), Some((since, _))) => {
                    if now.duration_since(*since) >= PAUSE_HOLD {
                        let _ = self.stream.send(&[OP_CANCEL]);
                        self.failed = Some(StreamError::Gate(reason));
                        continue;
                    }
                }
                (None, Some(_)) => {
                    self.paused = None;
                    self.rate = self.req.rate(0);
                    self.last_rate_check = now;
                    self.last_fresh = now;
                    self.send_ack()?;
                    if let Some(hook) = &self.req.on_pause {
                        hook(None);
                    }
                }
                (None, None) => {}
            }
            if self.paused.is_none() {
                if let Some(bytes) = self.rx.take_ready() {
                    return Ok(Some(bytes));
                }
                if self.rx.done() {
                    if !self.final_acked {
                        self.final_acked = true;
                        self.send_ack()?;
                    }
                    return Ok(None);
                }
                if now.duration_since(self.last_rate_check) >= RATE_CHECK {
                    self.last_rate_check = now;
                    let rate = self.req.rate(std::mem::take(&mut self.losses));
                    if xfer::rate_units(rate) != xfer::rate_units(self.rate) {
                        self.rate = rate;
                        self.send_ack()?;
                    }
                }
                if now.duration_since(self.last_fresh) >= timing::STALL {
                    self.stalls += 1;
                    if self.stalls > MAX_RETRIES {
                        return Err(StreamError::Other(format!(
                            "timed out waiting for {}",
                            self.stream.board
                        )));
                    }
                    self.reopen().await?;
                    continue;
                }
            }
            let since_ack = now.duration_since(self.last_ack);
            let due = since_ack >= KEEPALIVE
                || (self.paused.is_none()
                    && (u64::from(self.new_since_ack) >= u64::from(self.window / 2).max(1)
                        || (self.rx.has_gap() && since_ack >= ACK_GAP_EVERY)
                        || (self.new_since_ack > 0 && since_ack >= ACK_EVERY)
                        || (self.dup_since_ack && since_ack >= Duration::from_millis(200))));
            if due {
                self.send_ack()?;
            }
            let event = match self.stream.recv(Duration::from_millis(25)).await? {
                Some(event) => event,
                None => continue,
            };
            let Some(data) = xfer::Data::decode(&event) else {
                continue;
            };
            let arrival = self.rx.on_data(&data);
            if arrival.fresh {
                self.new_since_ack += 1;
                self.last_fresh = Instant::now();
                self.stalls = 0;
            }
            if arrival.duplicate {
                self.dup_since_ack = true;
            }
            if arrival.gap {
                self.losses += 1;
            }
            if let Some(offset) = arrival.bad_block {
                self.req.crc_errors.fetch_add(1, Ordering::Relaxed);
                self.losses += 1;
                log::warn!(
                    "{} SD block at {offset} of {} failed its length or CRC-32; requesting it again",
                    self.req.board.sender_id(),
                    self.req.name
                );
                self.reopen().await?;
            }
        }
    }

    /// Ends the transfer on the board (CANCEL; harmless if it already ended).
    pub(crate) fn close(self) {
        let _ = self.stream.send(&[OP_CANCEL]);
    }
}
/// Reads `[offset, offset + length)` whole (tails, probes, small files).
/// Returns the bytes (shorter at the end of the file) and the file size.
pub(crate) async fn read_range(
    stream: &mut BoardStream,
    req: &TransferRequest,
    offset: u64,
    length: u64,
    gate: &Gate,
) -> Result<(Vec<u8>, u64), StreamError> {
    let never = AtomicBool::new(false);
    let Some(mut fetch) = Fetch::open(stream, req, offset, length, gate, &never).await? else {
        return Ok((Vec::new(), offset));
    };
    let mut out = Vec::new();
    while let Some(bytes) = fetch.next().await? {
        out.extend_from_slice(&bytes);
    }
    let size = fetch.size;
    fetch.close();
    Ok((out, size))
}
/// The board's size and SHA-256 of the file as it is now.
///
/// A board hashes a large file over many service turns (the DAQ: 4 KB a turn,
/// tens of seconds for an 18 MB launch file in the r7 simulation) and answers
/// BUSY to requests meanwhile. Only the first request is preceded by a CANCEL
/// (a transfer the board still holds would make it BUSY); a retry or a BUSY
/// answer asks again without one, since a CANCEL abandons the hash in progress
/// and the board starts over: with a CANCEL on every retry a file that takes
/// longer than HASH_RETRY to hash never verified, and DAQ-Board's abandoned
/// hash also left its request slot BUSY ("SHA-256 refused: board busy").
pub(super) async fn board_hash(
    stream: &mut BoardStream,
    req: &TransferRequest,
    gate: &Gate,
    cancel: &AtomicBool,
) -> Result<xfer::HashAnswer, StreamError> {
    let deadline = Instant::now() + HASH_TIMEOUT;
    let mut cancel_first = true;
    let mut busy_since: Option<Instant> = None;
    loop {
        if std::mem::take(&mut cancel_first) {
            stream.send(&[OP_CANCEL])?;
        }
        // A HASH that overtook the CANCEL would have its hash abandoned by it.
        stream
            .settle_cancels(
                (Instant::now() + timing::OPEN_RETRY).min(deadline),
                gate,
                cancel,
            )
            .await?;
        stream.send(&xfer::encode_hash(req.dir, &req.name))?;
        let retry = (Instant::now() + timing::HASH_RETRY).min(deadline);
        let answer = loop {
            match stream.next_frame(retry, gate, cancel).await {
                Ok(Frame::Hash(answer)) => break Some(answer),
                Ok(_) => {}
                Err(StreamError::Other(e)) if e.starts_with("timed out") => break None,
                Err(e) => return Err(e),
            }
        };
        match answer {
            Some(a) if a.status == STATUS_OK => return Ok(a),
            Some(a) if a.status == STATUS_BUSY && Instant::now() < deadline => {
                let since = *busy_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= timing::HASH_BUSY_CANCEL {
                    cancel_first = true;
                    busy_since = None;
                }
                tokio::time::sleep(timing::HASH_BUSY_POLL).await;
            }
            Some(a) if a.status == STATUS_BAD_STATE => {
                return Err(StreamError::Gate(status_text(a.status).into()));
            }
            Some(a) => {
                return Err(StreamError::Other(format!(
                    "SHA-256 of {} refused: {}",
                    req.name,
                    status_text(a.status)
                )));
            }
            None if Instant::now() >= deadline => {
                return Err(StreamError::Other(format!(
                    "timed out waiting for the SHA-256 of {}",
                    req.name
                )));
            }
            None => {}
        }
    }
}
pub(super) fn sha256_file(path: &FsPath) -> std::io::Result<[u8; 32]> {
    use std::io::Read;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut file = std::fs::File::open(path)?;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        context.update(&buffer[..n]);
    }
    Ok(context.finish().as_ref().try_into().expect("32 bytes"))
}
/// Bytes of the local copy compared with the card when resuming.
pub(super) const RESUME_CHECK_BYTES: u64 = 512;
