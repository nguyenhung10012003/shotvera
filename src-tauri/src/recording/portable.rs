//! Recorder that works on every platform. Frames come from xcap's screen recorder (DXGI/WGC on
//! Windows, PipeWire/X11 on Linux, AVFoundation on macOS). They are cropped and scaled in Rust,
//! then encoded with OpenH264 or as a GIF. This recorder captures video only, without audio.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::encode::{self, Fitter, Frame, GifSink, LoopEnd, Mp4Sink, Msg, Sink};
use super::{Handle, Job, Outcome, RecordFormat};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

/// The xcap monitor with `id`. Looked up on the thread that uses it: on Windows a monitor wraps
/// an `HMONITOR` handle and cannot be moved to another thread.
fn find_monitor(id: u32) -> Result<xcap::Monitor, String> {
    xcap::Monitor::all()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|m| m.id().ok() == Some(id))
        .ok_or_else(|| "the display to record is no longer connected".to_string())
}

pub fn spawn(job: Job) -> Result<Handle, String> {
    let monitor_id = job.monitor_id;
    let capture_fps = job.fps;

    // Bounded, so frames are dropped rather than piling up in memory when encoding falls behind.
    let (tx, rx) = sync_channel::<Msg>(3);
    let stop = Arc::new(AtomicBool::new(false));

    // Capture thread: forwards xcap's frames until it is told to stop.
    let (ready_tx, ready_rx) = channel::<Result<(), String>>();
    let capture_handle = {
        let tx = tx.clone();
        let stop = stop.clone();
        thread::Builder::new()
            .name("shotvera-rec-capture".into())
            .spawn(move || {
                let (recorder, frames) = match find_monitor(monitor_id).and_then(|m| {
                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                    {
                        let opts = xcap::VideoRecorderOptions::default()
                            .fps(capture_fps)
                            .channel_capacity(2);
                        m.video_recorder_with_options(opts)
                            .map_err(|e| e.to_string())
                    }
                    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                    {
                        let _ = capture_fps;
                        m.video_recorder().map_err(|e| e.to_string())
                    }
                }) {
                    Ok(pair) => pair,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                if let Err(err) = recorder.start() {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                while !stop.load(Ordering::Acquire) {
                    match frames.recv_timeout(Duration::from_millis(50)) {
                        Ok(f) => {
                            let frame = Frame {
                                width: f.width,
                                height: f.height,
                                rgba: f.raw,
                            };
                            let _ = tx.try_send(Msg::Frame(Instant::now(), frame));
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {
                            let _ = tx.send(Msg::SourceEnded("the screen recorder stopped".into()));
                            break;
                        }
                    }
                }
                let _ = recorder.stop();
                // Drop receiver and recorder explicitly before the thread exits so DXGI
                // duplication resources are fully released before another recording starts.
                drop(frames);
                drop(recorder);
            })
            .map_err(|e| e.to_string())?
    };
    if let Err(err) = wait_ready(&ready_rx) {
        stop.store(true, Ordering::Release);
        let _ = capture_handle.join();
        return Err(err);
    }

    // Encode thread: owns the output file and waits for the capture thread to clean up on exit.
    let (ready_tx, ready_rx) = channel::<Result<(), String>>();
    let encode_stop = stop.clone();
    let done = thread::Builder::new()
        .name("shotvera-rec-encode".into())
        .spawn(move || {
            let stop = encode_stop;
            let sink: Result<Box<dyn Sink>, String> = match job.format {
                RecordFormat::Mp4 => {
                    Mp4Sink::create(&job.output, job.out_width, job.out_height, job.fps)
                        .map(|s| Box::new(s) as Box<dyn Sink>)
                }
                RecordFormat::Gif => GifSink::create(&job.output, job.out_width, job.out_height)
                    .map(|s| Box::new(s) as Box<dyn Sink>),
            };
            let sink = match sink {
                Ok(sink) => {
                    let _ = ready_tx.send(Ok(()));
                    sink
                }
                Err(err) => {
                    stop.store(true, Ordering::Release);
                    let _ = capture_handle.join();
                    let _ = ready_tx.send(Err(err.clone()));
                    return Err(err);
                }
            };
            let mut fitter = Fitter::new(Some(job.region), job.out_width, job.out_height);
            let result = encode::run(&rx, &mut fitter, sink, job.fps);
            // Drop the receiver before joining so the capture thread can never block on `tx.send`.
            drop(rx);
            stop.store(true, Ordering::Release);
            let _ = capture_handle.join();
            match result? {
                LoopEnd::Finished(duration) => Ok(Outcome::Saved {
                    path: job.output,
                    duration,
                    // This recorder has no audio, so a requested microphone is reported as unavailable.
                    mic_unavailable: job.microphone,
                }),
                LoopEnd::Cancelled => Ok(Outcome::Cancelled),
            }
        })
        .map_err(|e| e.to_string())?;
    if let Err(err) = wait_ready(&ready_rx) {
        stop.store(true, Ordering::Release);
        let _ = done.join();
        return Err(err);
    }
    Ok(Handle { tx, done })
}

fn wait_ready(rx: &Receiver<Result<(), String>>) -> Result<(), String> {
    match rx.recv_timeout(STARTUP_TIMEOUT) {
        Ok(result) => result,
        Err(_) => Err("the screen recorder did not start".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies that starting, stopping/cancelling, and restarting the recorder succeeds
    /// repeatedly on the same display (guards against DXGI output duplication leaks on Windows).
    #[test]
    #[ignore = "requires an active desktop display"]
    fn starts_and_stops_multiple_times_in_a_row() {
        let monitor = xcap::Monitor::all()
            .expect("list monitors")
            .into_iter()
            .next()
            .expect("at least one monitor");
        let monitor_id = monitor.id().expect("monitor id");
        let dir = std::env::temp_dir();

        for attempt in 1..=3 {
            let job = Job {
                format: RecordFormat::Mp4,
                output: dir.join(format!("shotvera-reopen-test-{attempt}.mp4")),
                temp_dir: dir.clone(),
                fps: 15,
                microphone: false,
                show_clicks: false,
                monitor_id,
                region: encode::RelRect {
                    x: 0.0,
                    y: 0.0,
                    width: 0.25,
                    height: 0.25,
                },
                local: (0.0, 0.0, 320.0, 240.0),
                monitor_size: (1280.0, 960.0),
                scale: 1.0,
                out_width: 320,
                out_height: 240,
            };
            let handle = spawn(job.clone())
                .unwrap_or_else(|e| panic!("attempt {attempt} failed to start: {e}"));
            thread::sleep(Duration::from_millis(150));
            handle.tx.send(Msg::Cancel).expect("send cancel");
            let outcome = handle
                .done
                .join()
                .expect("join encode thread")
                .unwrap_or_else(|e| panic!("attempt {attempt} failed to finish: {e}"));
            assert!(matches!(outcome, Outcome::Cancelled));
            let _ = std::fs::remove_file(&job.output);
        }
    }
}
