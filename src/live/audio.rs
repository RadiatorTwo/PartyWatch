//! Audio of one process tree via WASAPI process loopback, as continuous
//! 48 kHz stereo 16-bit PCM blocks stamped on the QPC clock (100 ns units).

/// Output sample rate in Hz.
pub const SAMPLE_RATE: u32 = 48_000;

/// Number of 48 kHz frames between `expected_qpc` and `now_qpc` (100 ns
/// units), rounded down; 0 if `now_qpc <= expected_qpc`.
pub fn gap_frames(expected_qpc: i64, now_qpc: i64) -> u32 {
    if now_qpc <= expected_qpc {
        return 0;
    }
    let frames = (now_qpc - expected_qpc) as i128 * SAMPLE_RATE as i128 / 10_000_000;
    frames.min(u32::MAX as i128) as u32
}

#[cfg(windows)]
pub use wasapi::{AudioBlock, AudioCapture};

#[cfg(windows)]
mod wasapi {
    use std::mem::ManuallyDrop;
    use std::sync::mpsc;
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::Win32::System::Variant::VT_BLOB;
    use windows::core::{HRESULT, IUnknown, Interface, Ref, implement};

    use super::{SAMPLE_RATE, gap_frames};

    const CHANNELS: usize = 2;
    /// `WAVE_FORMAT_IEEE_FLOAT` (mmreg.h).
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    /// WASAPI buffer size in 100 ns units (200 ms).
    const BUFFER_100NS: i64 = 2_000_000;
    /// How long `read` waits for the device event, in ms.
    const WAIT_MS: u32 = 20;
    /// Device timestamp drift beyond which the counted position is corrected.
    const MAX_DRIFT_100NS: i64 = 500_000;
    /// Upper bound for silence inserted at once (1 s), against absurd gaps.
    const MAX_GAP_FRAMES: u32 = SAMPLE_RATE;
    const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(5);

    /// PCM block, continuous with the previous one.
    pub struct AudioBlock {
        /// Start of the block on the QPC clock, 100 ns units.
        pub qpc: i64,
        /// Interleaved stereo, 48 kHz.
        pub samples: Vec<i16>,
    }

    /// Process-loopback capture of one process tree. Lives on one OS thread
    /// (COM interfaces are not `Send`), which it joins to the MTA.
    pub struct AudioCapture {
        client: IAudioClient,
        capture: IAudioCaptureClient,
        // Declared after the interfaces so it is closed after they are released.
        event: Event,
        qpc_freq: i64,
        /// QPC time of stream frame 0.
        origin: i64,
        /// Frames handed out so far.
        emitted: u64,
        /// Whether `origin` is final (first packet seen or silence emitted).
        anchored: bool,
        // Declared last: uninitializes COM after everything else is released.
        _com: Com,
    }

    struct Com;

    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: paired with the successful CoInitializeEx in `start`.
            unsafe { CoUninitialize() };
        }
    }

    struct Event(HANDLE);

    impl Drop for Event {
        fn drop(&mut self) {
            // SAFETY: handle created by CreateEventW and owned here.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    #[implement(IActivateAudioInterfaceCompletionHandler)]
    struct Activated(mpsc::SyncSender<()>);

    impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
        fn ActivateCompleted(
            &self,
            _op: Ref<IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            let _ = self.0.try_send(());
            Ok(())
        }
    }

    impl AudioCapture {
        /// Starts capturing the audio of `pid` and all its child processes.
        pub fn start(pid: u32) -> Result<AudioCapture> {
            // SAFETY: plain COM initialization for this thread.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .context("CoInitializeEx")?;
            let com = Com;

            let client = activate(pid)?;
            // 32-bit float, converted to i16 here: the engine's own float→i16
            // conversion adds ±1 LSB dither, so digital silence would not stay 0.
            let block_align = (CHANNELS * 4) as u16;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: CHANNELS as u16,
                nSamplesPerSec: SAMPLE_RATE,
                nAvgBytesPerSec: SAMPLE_RATE * block_align as u32,
                nBlockAlign: block_align,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            // SAFETY: plain COM calls; `format` outlives Initialize.
            let (capture, event) = unsafe {
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK
                            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                        BUFFER_100NS,
                        0,
                        &format,
                        None,
                    )
                    .context("IAudioClient::Initialize")?;
                let event = Event(CreateEventW(None, false, false, None)?);
                client.SetEventHandle(event.0)?;
                let capture: IAudioCaptureClient = client.GetService()?;
                (capture, event)
            };
            let qpc_freq = {
                let mut f = 0;
                // SAFETY: valid out pointer.
                unsafe { QueryPerformanceFrequency(&raw mut f)? };
                f
            };
            let mut audio = AudioCapture {
                client,
                capture,
                event,
                qpc_freq,
                origin: 0,
                emitted: 0,
                anchored: false,
                _com: com,
            };
            audio.origin = audio.now();
            // SAFETY: plain COM call.
            unsafe { audio.client.Start()? };
            Ok(audio)
        }

        /// Waits up to 20 ms for audio and returns everything up to now.
        /// Silence is filled in where the device delivered nothing.
        pub fn read(&mut self) -> Result<AudioBlock> {
            // SAFETY: valid event handle; a timeout is fine.
            unsafe { WaitForSingleObject(self.event.0, WAIT_MS) };
            let mut samples: Vec<i16> = Vec::new();
            let mut got_packet = false;
            loop {
                // SAFETY: plain COM call.
                if unsafe { self.capture.GetNextPacketSize()? } == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut dev_qpc = 0u64;
                // SAFETY: valid out pointers; the buffer is released below.
                unsafe {
                    self.capture.GetBuffer(
                        &raw mut data,
                        &raw mut frames,
                        &raw mut flags,
                        None,
                        Some(&raw mut dev_qpc),
                    )?
                };
                if frames == 0 {
                    // SAFETY: releases the (empty) buffer from GetBuffer.
                    unsafe { self.capture.ReleaseBuffer(0)? };
                    break;
                }
                got_packet = true;
                let len = frames as usize * CHANNELS;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let dev_qpc = (dev_qpc != 0
                    && flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0)
                    .then_some(dev_qpc as i64);

                if !self.anchored {
                    // First packet of the stream: it defines the stream origin.
                    self.origin =
                        dev_qpc.unwrap_or_else(|| self.now() - frames_100ns(frames as u64));
                    self.anchored = true;
                }
                let mut skip = 0usize;
                if let Some(dev) = dev_qpc {
                    let counted = self.pos(self.emitted + (samples.len() / CHANNELS) as u64);
                    if dev - counted > MAX_DRIFT_100NS {
                        let gap = gap_frames(counted, dev).min(MAX_GAP_FRAMES);
                        samples.resize(samples.len() + gap as usize * CHANNELS, 0);
                    } else if counted - dev > MAX_DRIFT_100NS {
                        skip = (gap_frames(dev, counted) as usize * CHANNELS).min(len);
                    }
                }
                if silent {
                    samples.resize(samples.len() + len - skip, 0);
                } else {
                    // SAFETY: WASAPI hands out `frames` frames of our float
                    // stereo format, valid until ReleaseBuffer.
                    let pcm = unsafe { std::slice::from_raw_parts(data as *const f32, len) };
                    // `as` saturates, so clipping is handled.
                    samples.extend(pcm[skip..].iter().map(|&x| (x * 32768.0).round() as i16));
                }
                // SAFETY: releases the buffer obtained above.
                unsafe { self.capture.ReleaseBuffer(frames)? };
            }

            if !got_packet {
                self.anchored = true;
                let end = self.pos(self.emitted + (samples.len() / CHANNELS) as u64);
                let gap = gap_frames(end, self.now()).min(MAX_GAP_FRAMES);
                samples.resize(samples.len() + gap as usize * CHANNELS, 0);
            }

            let qpc = self.pos(self.emitted);
            self.emitted += (samples.len() / CHANNELS) as u64;
            Ok(AudioBlock { qpc, samples })
        }

        /// QPC time of stream frame `frames`.
        fn pos(&self, frames: u64) -> i64 {
            self.origin + frames_100ns(frames)
        }

        /// Current QPC time in 100 ns units.
        fn now(&self) -> i64 {
            let mut c = 0;
            // SAFETY: valid out pointer; QPC cannot fail on XP and later.
            let _ = unsafe { QueryPerformanceCounter(&raw mut c) };
            (c as i128 * 10_000_000 / self.qpc_freq as i128) as i64
        }
    }

    impl Drop for AudioCapture {
        fn drop(&mut self) {
            // SAFETY: plain COM call.
            let _ = unsafe { self.client.Stop() };
        }
    }

    fn frames_100ns(frames: u64) -> i64 {
        (frames as i128 * 10_000_000 / SAMPLE_RATE as i128) as i64
    }

    /// Activates a process-loopback `IAudioClient` for the tree of `pid`.
    fn activate(pid: u32) -> Result<IAudioClient> {
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        // ManuallyDrop: PROPVARIANT's Drop runs PropVariantClear, which would
        // try to free the blob pointer below, which points at the stack.
        let mut prop = ManuallyDrop::new(PROPVARIANT::default());
        // SAFETY: writes the VT_BLOB arm of a zeroed PROPVARIANT; the blob
        // points at `params`, which outlives the activation.
        unsafe {
            let inner = &mut *prop.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB {
                cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: &raw const params as *mut u8,
            };
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
        // SAFETY: all pointers are valid for the call; the operation and the
        // handler are kept alive until completion.
        let op = unsafe {
            ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&raw const *prop),
                &handler,
            )
        }
        .context("ActivateAudioInterfaceAsync")?;
        if rx.recv_timeout(ACTIVATE_TIMEOUT).is_err() {
            bail!("audio activation timed out");
        }
        let mut hr = HRESULT(0);
        let mut unknown: Option<IUnknown> = None;
        // SAFETY: valid out pointers; the operation has completed.
        unsafe { op.GetActivateResult(&raw mut hr, &raw mut unknown)? };
        hr.ok().context("process loopback activation")?;
        let unknown = unknown.context("activation returned no interface")?;
        Ok(unknown.cast()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gap_fills_silence_up_to_now() {
        assert_eq!(gap_frames(0, 10_000_000), 48_000);
        assert_eq!(gap_frames(0, 208_333), 999);
        assert_eq!(gap_frames(5, 5), 0);
        assert_eq!(gap_frames(10, 5), 0);
    }

    /// Captures PartyWatch's own (silent) process into memory; nothing is
    /// shown or played.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs an audio device and Windows 10 2004+"]
    fn own_process_capture_is_continuous() {
        use std::time::{Duration, Instant};

        let mut audio = AudioCapture::start(std::process::id()).expect("start");
        let begin = Instant::now();
        let mut total = 0u64;
        let mut prev: Option<(i64, u64)> = None;
        while begin.elapsed() < Duration::from_secs(1) {
            let block = audio.read().expect("read");
            assert_eq!(block.samples.len() % 2, 0, "not stereo");
            assert!(
                block.samples.iter().all(|&s| s == 0),
                "silent process not silent"
            );
            let frames = (block.samples.len() / 2) as u64;
            if let Some((qpc, n)) = prev {
                let expected = qpc + (n as i128 * 10_000_000 / 48_000) as i64;
                assert!(
                    (block.qpc - expected).abs() <= 1,
                    "gap: {} vs {expected}",
                    block.qpc
                );
            }
            prev = Some((block.qpc, frames));
            total += frames;
        }
        assert!(
            (48_000 - 2_400..=48_000 + 2_400).contains(&total),
            "{total} frames in 1 s"
        );
    }
}
