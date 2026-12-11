//! Mouse gestures that Android has no direct input for, made of touches.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedSender;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VIRTUAL_KEY};

use crate::pb::ctl::{InputEvent, Touch, TouchEvent, input_event::Type as Ev};

/// Is `vk` held down (as of the message being handled)?
pub fn held(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetKeyState(vk.0 as i32) < 0 }
}

/// Wheel notches (positive = up, or right for a tilt) -> Android's (vertical, horizontal) scroll,
/// positive = up / right. Shift turns the wheel sideways, as in Windows apps.
pub fn wheel_axes(notches: f32, tilt: bool, shift: bool) -> (f32, f32) {
    match (tilt, shift) {
        (true, _) => (0.0, notches),
        (false, true) => (0.0, -notches),
        (false, false) => (notches, 0.0),
    }
}

/// Touch identifiers of the two pinch fingers (clear of the mouse's and real touches').
const FINGERS: [i32; 2] = [10, 11];
/// Finger spread per wheel notch.
const STEP: f32 = 1.18;
/// The fingers lift once the wheel has been still this long.
const IDLE: Duration = Duration::from_millis(160);

/// Ctrl + mouse wheel: a two-finger pinch around the pointer (maps, photos, web pages).
#[derive(Default)]
pub struct Pinch {
    state: Mutex<PinchState>,
}

#[derive(Default)]
struct PinchState {
    /// Wheel notches not yet turned into finger movement (positive zooms in).
    pending: f32,
    running: bool,
    last: Option<Instant>,
}

/// Finger spread limits for a `w`x`h` display: wide enough for Android to see a pinch (it
/// ignores spans under about 27 mm), narrow enough to stay on the screen.
fn spread_limits(w: f32, h: f32) -> (f32, f32) {
    let short = w.min(h).max(1.0);
    let max = short * 0.46;
    (short * 0.2, max)
}

/// The two finger positions at spread `r` around `c`, kept on a `w`x`h` display.
fn fingers(c: (f32, f32), r: f32, (w, h): (f32, f32)) -> [(f32, f32); 2] {
    let cx = c.0.clamp(r.min(w / 2.0), (w - 1.0 - r).max(w / 2.0));
    let y = c.1.clamp(0.0, h - 1.0);
    [((cx - r).max(0.0), y), ((cx + r).min(w - 1.0), y)]
}

impl Pinch {
    /// `notches` of Ctrl + wheel at `center` of a `size` display (in its shown coordinates);
    /// `map` turns a shown point into the display's touch coordinates.
    pub fn wheel(
        self: &Arc<Self>,
        notches: f32,
        center: (f32, f32),
        size: (f32, f32),
        display: i32,
        input: UnboundedSender<InputEvent>,
        map: impl Fn(f32, f32) -> (i32, i32) + Send + Sync + 'static,
    ) {
        {
            let mut s = self.state.lock().unwrap();
            s.pending += notches;
            s.last = Some(Instant::now());
            if s.running {
                return;
            }
            s.running = true;
        }
        let me = self.clone();
        super::spawn(async move { me.run(center, size, display, input, map).await });
    }

    async fn run(
        &self,
        center: (f32, f32),
        size: (f32, f32),
        display: i32,
        input: UnboundedSender<InputEvent>,
        map: impl Fn(f32, f32) -> (i32, i32) + Sync,
    ) {
        let (min_r, max_r) = spread_limits(size.0, size.1);
        let send = |r: f32, down: bool| {
            let touches = fingers(center, r, size)
                .iter()
                .zip(FINGERS)
                .map(|(&(x, y), id)| {
                    let (x, y) = map(x, y);
                    let pressure = if down { 1 } else { 0 };
                    Touch { x, y, identifier: id, pressure, touch_major: if down { 8 } else { 0 }, ..Default::default() }
                })
                .collect();
            let _ = input.send(InputEvent { r#type: Some(Ev::TouchEvent(TouchEvent { touches, display })) });
        };
        let mut down: Option<f32> = None;
        loop {
            let n = {
                let mut s = self.state.lock().unwrap();
                let n = std::mem::take(&mut s.pending);
                if n == 0.0 && s.last.is_none_or(|t| t.elapsed() >= IDLE) {
                    s.running = false;
                    break;
                }
                n
            };
            if n == 0.0 {
                tokio::time::sleep(Duration::from_millis(15)).await;
                continue;
            }
            let zoom_in = n > 0.0;
            let from = match down {
                Some(r) => r,
                None => {
                    let r = if zoom_in { min_r } else { max_r };
                    send(r, true);
                    tokio::time::sleep(Duration::from_millis(16)).await;
                    r
                }
            };
            let to = (from * STEP.powf(n)).clamp(min_r, max_r);
            for i in 1..=4 {
                send(from + (to - from) * i as f32 / 4.0, true);
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
            if (zoom_in && to >= max_r) || (!zoom_in && to <= min_r) {
                // Out of room: lift the fingers so the next notch grips again.
                send(to, false);
                down = None;
                tokio::time::sleep(Duration::from_millis(30)).await;
            } else {
                down = Some(to);
            }
        }
        if let Some(r) = down {
            send(r, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_directions_match_windows() {
        assert_eq!(wheel_axes(1.0, false, false), (1.0, 0.0), "wheel up scrolls up");
        assert_eq!(wheel_axes(-2.0, false, false), (-2.0, 0.0));
        assert_eq!(wheel_axes(1.0, true, false), (0.0, 1.0), "tilt right scrolls right");
        assert_eq!(wheel_axes(1.0, false, true), (0.0, -1.0), "Shift + wheel up scrolls left");
    }

    #[test]
    fn fingers_stay_on_the_screen_and_apart() {
        let size = (1080.0, 1920.0);
        let (min_r, max_r) = spread_limits(size.0, size.1);
        assert!(min_r * 2.0 >= 340.0, "span must reach Android's minimum at 320 dpi");
        for &c in &[(0.0, 0.0), (540.0, 960.0), (1079.0, 1919.0), (30.0, 500.0)] {
            for r in [min_r, max_r] {
                let [a, b] = fingers(c, r, size);
                for p in [a, b] {
                    assert!(p.0 >= 0.0 && p.0 <= size.0 - 1.0 && p.1 >= 0.0 && p.1 <= size.1 - 1.0, "{p:?}");
                }
                assert!((b.0 - a.0 - 2.0 * r).abs() < 1.0, "spread kept near the edge: {a:?} {b:?}");
            }
        }
    }
}
