// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Shows a JSON scene with a stand-in core and the pinned test fonts.

use std::env;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ned_base::{InputSeq, InterruptState};
use ned_display::{
    CorePhase, CoreStatus, DisplayRow, EchoSnap, InputEvent, InputLane, Key, KeyCode, KeyOrText,
    KeyboardOpts, LifecycleEvent, MetricsTable, Mods, Publisher, RowKind, Run, RunFlags, Snapshot, StyleId,
    StyleTable, UiMsg, input_lane, publish_channel,
};
use ned_platform::gui::window::WindowOpts;
use ned_render::Scene;
use ned_ui::{EarlyConfig, FontSourceChoice, Ui, UiHandle, UiInit, UiOptions};

fn main() -> ExitCode {
    let started = Instant::now();
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(path) = args.first() else {
        eprintln!("usage: scene_window <scene.json> [--seconds N]");
        return ExitCode::FAILURE;
    };
    let Ok(seconds) = timeout(&args) else {
        eprintln!("scene_window: --seconds needs a finite nonnegative duration");
        return ExitCode::FAILURE;
    };
    match run(Path::new(path), seconds, started) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("scene_window: {err}");
            ExitCode::FAILURE
        }
    }
}

fn timeout(args: &[String]) -> Result<Option<Duration>, ()> {
    let Some(i) = args.iter().position(|a| a == "--seconds") else {
        return Ok(None);
    };
    let seconds = args.get(i + 1).ok_or(())?.parse().map_err(|_| ())?;
    let duration = Duration::try_from_secs_f64(seconds).map_err(|_| ())?;
    Instant::now().checked_add(duration).ok_or(())?;
    Ok(Some(duration))
}

fn run(path: &Path, seconds: Option<Duration>, started: Instant) -> Result<(), Box<dyn std::error::Error>> {
    let scene = Scene::load(path)?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fonts = FontSourceChoice::Config(root.join("tests/fonts/fonts.conf"));
    let ui = Ui::new(UiOptions {
        process_start: started,
        fonts,
        present_timing: false,
    })?;
    let handle = ui.handle();
    let (publisher, snapshots) =
        publish_channel(Snapshot::default(), handle.snapshot_waker(), Arc::new(|| {}));
    let (input, lane) = input_lane();
    let early = EarlyConfig {
        window: WindowOpts {
            title: format!("ned scene {}", path.display()),
            ..WindowOpts::default()
        },
        font: scene.font(),
        ..EarlyConfig::default()
    };
    let core = StandIn {
        scene,
        publisher,
        lane,
        handle,
        deadline: seconds
            .map(|s| Instant::now().checked_add(s).ok_or("duration out of range"))
            .transpose()?,
    };
    ned_base::spawn_named("ned-core".to_owned(), ned_base::Role::Core, move || core.run())?;
    let stats = ui.run(UiInit {
        input,
        snapshots,
        interrupt: Arc::new(InterruptState::default()),
        keyboard: KeyboardOpts::default(),
        early: Some(early),
        bare: false,
    })?;
    println!(
        "scene_window: first frame after {:?}, {} frames, last frame {:?}, last key to present {:?}",
        stats.first_frame, stats.frames, stats.last_prepare, stats.last_key_to_present
    );
    Ok(())
}

struct StandIn {
    scene: Scene,
    publisher: Publisher,
    lane: InputLane,
    handle: UiHandle,
    deadline: Option<Instant>,
}

#[derive(Default)]
struct Shown {
    metrics: Option<Arc<MetricsTable>>,
    echo: Option<String>,
    input_seq: InputSeq,
    after_c_x: bool,
}

enum Received {
    Nothing,
    Changes,
    Quit,
}

impl StandIn {
    #[expect(
        clippy::disallowed_methods,
        reason = "the stand-in core polls the input lane on its own thread"
    )]
    fn run(mut self) {
        let styles = Arc::new(self.scene.styles());
        let mut shown = Shown::default();
        let mut seq = 0;
        while !self.deadline.is_some_and(|d| Instant::now() >= d) {
            match Self::receive(&mut self.lane, &mut shown) {
                Received::Quit => break,
                Received::Changes => {
                    seq += 1;
                    self.publish(seq, &styles, &shown);
                }
                Received::Nothing => {}
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        self.handle.exit();
    }

    fn receive(lane: &mut InputLane, shown: &mut Shown) -> Received {
        let mut received = Received::Nothing;
        while let Some(msg) = lane.try_recv() {
            received = Received::Changes;
            match msg {
                UiMsg::Metrics(table) => shown.metrics = Some(table),
                UiMsg::Input(InputEvent::Key {
                    seq,
                    chord,
                    interrupt,
                    ..
                }) => {
                    let description = match &chord {
                        KeyOrText::Chord(key) => key.to_string(),
                        KeyOrText::Text(text) => format!("text {text:?}"),
                    };
                    println!(
                        "scene_window: key {} {description} (interrupt {interrupt:?})",
                        seq.0
                    );
                    if shown.after_c_x && chord == ctrl('c') {
                        return Received::Quit;
                    }
                    shown.after_c_x = chord == ctrl('x');
                    shown.input_seq = seq;
                    shown.echo = Some(description);
                }
                UiMsg::Lifecycle(LifecycleEvent::CloseRequested { .. })
                | UiMsg::Display(ned_display::DisplayEvent::Lost { .. }) => return Received::Quit,
                _ => {}
            }
        }
        received
    }

    fn publish(&self, seq: u64, styles: &Arc<StyleTable>, shown: &Shown) {
        let Some(metrics) = &shown.metrics else {
            return;
        };
        let mut frame = self.scene.frame(metrics, styles);
        if let Some(text) = &shown.echo {
            frame.echo = Arc::new(EchoSnap {
                rect: frame.echo.rect,
                rows: vec![echo_row(text, metrics)],
                prompt: None,
                over: None,
            });
        }
        self.publisher.publish(Snapshot {
            seq,
            input_seq: shown.input_seq,
            styles: Arc::clone(styles),
            frames: [frame].into_iter().collect(),
            status: CoreStatus {
                phase: CorePhase::Running,
                ..CoreStatus::default()
            },
            ..Snapshot::default()
        });
    }
}

fn ctrl(c: char) -> KeyOrText {
    KeyOrText::Chord(Key::new(KeyCode::Char(c), Mods::CTRL))
}

fn echo_row(text: &str, metrics: &MetricsTable) -> Arc<DisplayRow> {
    let cells = u16::try_from(text.chars().count()).unwrap_or(u16::MAX);
    let mut row = DisplayRow::new(RowKind::Echo, metrics.cell_h, metrics.baseline);
    row.text = text.into();
    row.runs = Box::new([Run {
        x: 0,
        w: u32::from(cells) * u32::from(metrics.cell_w),
        cells,
        text: (0, u32::try_from(text.len()).unwrap_or(u32::MAX)),
        style: StyleId::DEFAULT,
        fg: None,
        bg: None,
        flags: if text.is_ascii() {
            RunFlags::ASCII
        } else {
            RunFlags::empty()
        },
        marks: StyleId::DEFAULT,
    }]);
    Arc::new(row.sealed())
}
