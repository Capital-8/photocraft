//! Opening an SVG asks for its size first (#8910): an SVG has no pixel size of its own, so a
//! small icon would otherwise open small. Width and Height start at the drawing's own size and
//! keep its proportions; OK opens the drawing scaled to them, its shapes still shapes, so it stays
//! sharp at any size.
//!
//! Only files picked in File › Open or dropped on the window ask. `file.open {"path"}` from a
//! script or agent never opens a dialog: it opens at the drawing's own size, or at `"svgScale"` ×
//! it. The drawing's size is read in a background job, like the open itself, so a large file
//! doesn't hold up the window. The dialog is a hosted parameter dialog (one per file), so
//! `ui.inspect`, `ui.dialog.set` and `ui.dialog.confirm` drive it; only Width and Height can be set:
//! the file and the measured size are fixed when it opens.
//!
//! OK opens only the version of the file whose size was read: a file that changed meanwhile is
//! read again and asks again. A dropped file's tab stays by the tabs it was dropped between when
//! others close before it opens ([`DropSlot`]).

use craft::ui::contract::Bind;
use craft::ui::dialog::DialogId;
use craft::ui::patterns::form_dialogs::{DialogFields, FieldValue, HostedParamDialog, Param, ParamDialog, ParamKind, ParamResult};
use craft::ui::runtime::env::Label;
use photocraft_doc::DocId;
use photocraft_engine::Session;
use photocraft_engine::jobs::{OpenSource, SourceFingerprint};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::PhotocraftApp;

/// The dialog's key.
pub const KEY: &str = "file.open.svg";
const WIDTH: &str = "width";
const HEIGHT: &str = "height";
/// The drawing's own width and height in px: kept in the dialog's values, which no request can set.
const NATURAL_WIDTH: &str = "naturalWidth";
const NATURAL_HEIGHT: &str = "naturalHeight";
/// The file the dialog opens.
const PATH: &str = "path";
/// The tab slot a dropped file goes to (a [`DropSlot`] as JSON text).
const SLOT: &str = "slot";
/// The version of the file whose size was read ([`stamp`]).
const SOURCE: &str = "source";
/// The job that reads a drawing's size before the dialog opens.
pub const MEASURE_JOB: &str = "file.open.svgSize";

/// Where a dropped SVG's tab goes: the slot it was dropped on and the documents around it, so
/// tabs closed before it opens don't move it off its neighbour.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DropSlot {
    slot: usize,
    /// The documents left of the slot.
    left: Vec<DocId>,
    /// The document right of the drop, when there was one.
    right: Option<DocId>,
}

impl DropSlot {
    /// `slot` among `session`'s documents, `right` being the one right of the drop.
    pub(crate) fn new(session: &Session, slot: usize, right: Option<DocId>) -> Self {
        let left = session.documents().iter().map(|d| d.doc.id).take_while(|id| Some(*id) != right).collect();
        Self { slot, left, right }
    }

    /// The slot among the documents open now.
    pub(crate) fn now(&self, session: &Session) -> usize {
        let at = |id: DocId| session.documents().iter().position(|d| d.doc.id == id);
        let closed = self.left.iter().filter(|id| at(**id).is_none()).count();
        let slot = self.slot.saturating_sub(closed);
        // Never past the right neighbour (a file dropped with this one may have closed too).
        self.right.and_then(at).map_or(slot, |right| slot.min(right))
    }
}

/// An SVG whose size is being read: the job, the file, the tab slot it was dropped on, and
/// whether it is read again because the file changed while the dialog was open.
pub struct Measure {
    pub job: photocraft_engine::jobs::JobId,
    pub path: String,
    pub slot: Option<DropSlot>,
    pub changed: bool,
}

/// A dropped SVG's tab slot follows the tabs closed while the worker `job` was opening it.
pub(crate) fn follow_slot(app: &mut PhotocraftApp, job: photocraft_engine::jobs::JobId, tab: &mut crate::jobs_ui::OpenTab) {
    if let Some(at) = app.svg_open_slots.iter().position(|(open, _)| *open == job) {
        let (_, slot) = app.svg_open_slots.remove(at);
        tab.slot = Some(slot.now(&app.session));
    }
}

/// A file's version as the dialog keeps it.
fn stamp(source: &SourceFingerprint) -> String {
    format!("{source:?}")
}

/// The version of the file at `path` now.
fn version(path: &str) -> photocraft_engine::Result<SourceFingerprint> {
    SourceFingerprint::of(&OpenSource::Path(path.to_string()))
}

fn changed_message() -> String {
    tl!("The file changed on disk. Check the size again.").to_string()
}

/// Whether the hosted dialog with `key` is this one.
pub fn owns(key: &str) -> bool {
    key == KEY
}

/// The file the open Open SVG dialog `id` opens, for judging automation's answer as `file.open`.
pub(crate) fn path_of(app: &PhotocraftApp, id: DialogId) -> Option<String> {
    app.framework.dialogs.get_by_id::<HostedParamDialog>(id)?.fields().text(PATH).map(str::to_owned)
}

/// Does opening the file at `path` from File › Open or a drop ask for its size?
pub fn asks(path: &str) -> bool {
    cfg!(not(target_arch = "wasm32")) && std::path::Path::new(path).extension().is_some_and(|e| e.eq_ignore_ascii_case("svg") || e.eq_ignore_ascii_case("svgz"))
}

/// Ask for the size of the SVG at `path` (its tab going to `slot`), then open it. A file already
/// open is shown instead. With background jobs on, the drawing's size is read on a worker and
/// the dialog opens when it lands ([`on_measure_event`]).
#[cfg(not(target_arch = "wasm32"))]
pub fn ask(app: &mut PhotocraftApp, path: &str, slot: Option<DropSlot>) -> Result<(), String> {
    if app.show_if_open(path) {
        return Ok(());
    }
    measure(app, path, slot, false)
}

/// Read the drawing's size, then open the dialog; `changed`: say the file changed.
#[cfg(not(target_arch = "wasm32"))]
fn measure(app: &mut PhotocraftApp, path: &str, slot: Option<DropSlot>, changed: bool) -> Result<(), String> {
    let read = |p: &str| -> photocraft_engine::Result<(f32, f32, String)> {
        // Taken before the read, so any change from here on is noticed at OK.
        let source = stamp(&version(p)?);
        let bytes = photocraft_format::read_file(std::path::Path::new(p)).map_err(|e| photocraft_engine::EngineError::Other(format!("{p}: {e}")))?;
        let (w, h) = photocraft_io::svg::drawing_size(&bytes).map_err(|e| photocraft_engine::EngineError::Other(e.to_string()))?;
        Ok((w, h, source))
    };
    if !app.background_jobs {
        return match read(path) {
            Ok((w, h, source)) => {
                open_dialog(app, path, slot, (w, h), &source, changed);
                Ok(())
            }
            // The usual open reports why the file can't be read.
            Err(_) => app.open_svg_placed(path, slot).map(|_| ()),
        };
    }
    let p = path.to_string();
    let work = move |_: &photocraft_engine::jobs::JobCtx| read(&p);
    let apply = |_: &mut photocraft_engine::CoreSession, (w, h, source): (f32, f32, String)| Ok(json!([w, h, source]));
    let label = crate::i18n::fmt(tl!("Reading {name}"), &[("name", &crate::file_open::display_name(path))]);
    match app.session.start_job(MEASURE_JOB, json!({"path": path}), &label, false, work, apply).map_err(|e| e.to_string())? {
        photocraft_engine::jobs::Started::Done(v) => finish_measure(app, path, slot, changed, Ok(&v)),
        photocraft_engine::jobs::Started::Job(job) => app.svg_measures.push(Measure { job, path: path.to_string(), slot, changed }),
    }
    Ok(())
}

/// The web opens files from their bytes and never asks ([`asks`] is false there).
#[cfg(target_arch = "wasm32")]
pub fn ask(app: &mut PhotocraftApp, path: &str, slot: Option<DropSlot>) -> Result<(), String> {
    measure(app, path, slot, false)
}

#[cfg(target_arch = "wasm32")]
fn measure(app: &mut PhotocraftApp, path: &str, slot: Option<DropSlot>, _changed: bool) -> Result<(), String> {
    app.open_svg_placed(path, slot).map(|_| ())
}

/// A finished [`MEASURE_JOB`]: opens the dialog, or (when the file can't be read as an SVG) the
/// usual open, which reports why. A cancelled read opens nothing. `true` when the event was one
/// of these jobs.
pub fn on_measure_event(app: &mut PhotocraftApp, e: &photocraft_engine::jobs::JobEvent) -> bool {
    use photocraft_engine::jobs::JobOutcome;
    let Some(at) = app.svg_measures.iter().position(|m| m.job == e.id) else { return false };
    let m = app.svg_measures.remove(at);
    match &e.outcome {
        JobOutcome::Done(v) => finish_measure(app, &m.path, m.slot, m.changed, Ok(v)),
        JobOutcome::Failed(_) => finish_measure(app, &m.path, m.slot, m.changed, Err(())),
        JobOutcome::Cancelled => {}
    }
    true
}

fn finish_measure(app: &mut PhotocraftApp, path: &str, slot: Option<DropSlot>, changed: bool, size: Result<&Value, ()>) {
    let dim = |v: &Value, i: usize| v.get(i).and_then(Value::as_f64).filter(|x| x.is_finite() && *x > 0.0).map(|x| x as f32);
    let read = size.ok().and_then(|v| Some((dim(v, 0)?, dim(v, 1)?, v.get(2)?.as_str()?)));
    match read {
        Some((w, h, source)) => open_dialog(app, path, slot, (w, h), source, changed),
        None => {
            if let Err(e) = app.open_svg_placed(path, slot) {
                app.open_failed(&crate::file_open::display_name(path), &e);
            }
        }
    }
}

fn open_dialog(app: &mut PhotocraftApp, path: &str, slot: Option<DropSlot>, (w, h): (f32, f32), source: &str, changed: bool) {
    let (width, height) = (f64::from(w).round().max(1.0), f64::from(h).round().max(1.0));
    let mut fields = DialogFields::from_pairs([
        (WIDTH, FieldValue::Number(width)),
        (HEIGHT, FieldValue::Number(height)),
        (NATURAL_WIDTH, FieldValue::Number(f64::from(w))),
        (NATURAL_HEIGHT, FieldValue::Number(f64::from(h))),
        (PATH, FieldValue::Text(path.to_string())),
        (SOURCE, FieldValue::Text(source.to_string())),
    ]);
    if let Some(text) = slot.and_then(|slot| serde_json::to_string(&slot).ok()) {
        fields.set(SLOT, FieldValue::Text(text));
    }
    let max = f64::from(photocraft_io::svg::MAX_SIDE);
    let dialog = HostedParamDialog::new(app.ctx(), KEY, fields, move |fields| {
        let size = |key: &'static str, label: Label, default: f64, follow: fn(&mut DialogFields)| {
            Param::new(key, label, ParamKind::number(Some(1.0), Some(max), default, 1.0, 0)).on_change(follow)
        };
        // Proportions are kept: Width and Height move together.
        let rows = vec![
            size(WIDTH, tl!("Width").into(), width, |f| keep_proportions(f, WIDTH, HEIGHT)),
            size(HEIGHT, tl!("Height").into(), height, |f| keep_proportions(f, HEIGHT, WIDTH)),
        ];
        ParamDialog::command(KEY, tl!("Open SVG"), rows).values(Bind::bound(fields))
    })
    // One dialog for each file asked about at once; OK is judged before the dialog closes ([`check`]).
    .instance(path)
    .held_ok();
    let id = app.framework.dialogs.open(dialog);
    if changed && let Some(dialog) = app.framework.dialogs.get_mut_by_id::<HostedParamDialog>(id) {
        dialog.set_notes(vec![Label::from(changed_message())]);
    }
}

fn natural(f: &DialogFields) -> Option<(f32, f32)> {
    let get = |key: &str| f.number(key).filter(|v| v.is_finite() && *v > 0.0).map(|v| v as f32);
    get(NATURAL_WIDTH).zip(get(NATURAL_HEIGHT))
}

/// The other side of the drawing for one side of `side` px: kept in proportion, a whole pixel and
/// at least 1 px: how the dialog fills the other field in.
fn derived(side: f32, n_other: f32, n_this: f32) -> f32 {
    (side * n_other / n_this).round().max(1.0)
}

/// `edited`'s side was changed: its value is a whole pixel and `other` follows in proportion.
fn keep_proportions(f: &mut DialogFields, edited: &str, other: &str) {
    let Some((nw, nh)) = natural(f) else { return };
    let Some(side) = f.number(edited).filter(|v| v.is_finite()) else { return };
    let max = photocraft_io::svg::MAX_SIDE as f32;
    let side = (side as f32).round().clamp(1.0, max);
    let (n_edited, n_other) = if edited == WIDTH { (nw, nh) } else { (nh, nw) };
    f.set(edited, FieldValue::Number(f64::from(side)));
    f.set(other, FieldValue::Number(f64::from(derived(side, n_other, n_edited).min(max))));
}

/// The scale the dialog's Width and Height ask for. They must be sizes of at least 1 px that some
/// scale opens the drawing at (each side rounded to a whole pixel, as the import does), so the
/// dialog's own defaults and the other side it fills in are always accepted. The scale is the one
/// of Width or Height when it gives both sizes, else one in the middle of the scales that do.
fn scale(f: &DialogFields) -> Result<f32, String> {
    let (nw, nh) = natural(f).ok_or("the drawing's size is unknown")?;
    let side = |k: &str| f.number(k).filter(|v| v.is_finite() && *v >= 1.0).map(|v| v.round() as f32);
    let (w, h) = side(WIDTH).zip(side(HEIGHT)).ok_or_else(|| tl!("Width and Height must be at least 1 px").to_string())?;
    // The canvas side the import makes of a drawing side `n` at scale `k`.
    let opens = |k: f32| k.is_finite() && k > 0.0 && (nw * k).round().max(1.0) == w && (nh * k).round().max(1.0) == h;
    // The scales whose rounding gives each side; a side of 1 px is also the floor of smaller ones.
    let range = |s: f32, n: f32| (if s <= 1.0 { 0.0 } else { (s - 0.5) / n }, (s + 0.5) / n);
    let ((lw, hw), (lh, hh)) = (range(w, nw), range(h, nh));
    [w / nw, h / nh, (lw.max(lh) + hw.min(hh)) / 2.0]
        .into_iter()
        .find(|&k| opens(k))
        .ok_or_else(|| tl!("Width and Height must keep the drawing's proportions").to_string())
}

/// The file's version when the dialog measured it, or `None` when the file is another version now (or gone).
fn unchanged(f: &DialogFields) -> Option<SourceFingerprint> {
    let measured = f.text(SOURCE);
    version(f.text(PATH)?).ok().filter(|now| measured == Some(stamp(now).as_str()))
}

fn slot_of(f: &DialogFields) -> Option<DropSlot> {
    f.text(SLOT).and_then(|text| serde_json::from_str(text).ok())
}

/// The held OK's check: Width and Height keep the drawing's proportions, and the file is the version
/// whose size they show. A file changed meanwhile is read again and asks again.
pub(crate) fn check(app: &mut PhotocraftApp, result: &ParamResult) -> Result<(), Label> {
    scale(&result.fields).map_err(Label::from)?;
    if unchanged(&result.fields).is_none() {
        // Changed or gone since its size was read: the sizes on show aren't this file's.
        reask(app, &result.fields);
        return Err(Label::from(changed_message()));
    }
    Ok(())
}

/// Asks again for the file of a dialog whose sizes aren't its file's any more: the usual open reports why a gone file
/// can't be read.
fn reask(app: &mut PhotocraftApp, f: &DialogFields) {
    let Some(path) = f.text(PATH) else { return };
    if let Err(e) = measure(app, path, slot_of(f), true) {
        app.open_failed(&crate::file_open::display_name(path), &e);
    }
}

/// OK: opens the drawing at the size chosen.
pub(crate) fn run(app: &mut PhotocraftApp, _ctx: &egui::Context, result: ParamResult) {
    let f = &result.fields;
    let Some(path) = f.text(PATH).map(str::to_owned) else { return };
    let outcome = open_chosen(app, &path, f);
    if let Err(e) = outcome {
        app.open_failed(&crate::file_open::display_name(&path), &e);
    }
}

fn open_chosen(app: &mut PhotocraftApp, path: &str, f: &DialogFields) -> Result<(), String> {
    let k = scale(f)?;
    // Opened meanwhile: show it.
    if app.show_if_open(path) {
        return Ok(());
    }
    let Some(source) = unchanged(f) else {
        reask(app, f);
        return Ok(());
    };
    // The open itself refuses any other version, should the file change from here on.
    app.session.svg_open_source = Some(source);
    let r = app.open_svg_scaled(path, k, slot_of(f));
    app.session.svg_open_source = None;
    r.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dialog's values for a drawing of `n` px asked to open at `w` × `h`.
    fn fields(n: (f64, f64), w: FieldValue, h: FieldValue) -> DialogFields {
        DialogFields::from_pairs([(NATURAL_WIDTH, FieldValue::Number(n.0)), (NATURAL_HEIGHT, FieldValue::Number(n.1)), (WIDTH, w), (HEIGHT, h)])
    }

    fn sized(n: (f64, f64), w: f64, h: f64) -> DialogFields {
        fields(n, FieldValue::Number(w), FieldValue::Number(h))
    }

    #[test]
    fn width_and_height_set_the_scale_and_svg_files_ask() {
        assert_eq!(scale(&sized((20.0, 10.0), 80.0, 40.0)), Ok(4.0));
        // A missing, hostile or too small side is an error, not a silent 1×.
        for bad in [FieldValue::Text("x".into()), FieldValue::Number(0.0), FieldValue::Number(-5.0), FieldValue::Number(f64::NAN)] {
            assert!(scale(&fields((20.0, 10.0), bad.clone(), FieldValue::Number(40.0))).is_err(), "{bad:?}");
        }
        let mut missing = sized((20.0, 10.0), 80.0, 40.0);
        missing.remove(WIDTH);
        assert!(scale(&missing).is_err());
        // Width and Height that don't keep the proportions are refused; whole-pixel rounding isn't.
        assert!(scale(&sized((20.0, 10.0), 80.0, 10.0)).is_err());
        assert!(scale(&sized((3.0, 7.0), 10.0, 23.0)).is_ok(), "23 is 23.33 rounded");
        // A thin drawing: the dialog lifts the side that rounds to 0 to 1 px, and opens at that.
        let height = f64::from(derived(10.0, 10.0, 1000.0));
        assert_eq!(height, 1.0);
        assert_eq!(scale(&sized((1000.0, 10.0), 10.0, height)), Ok(0.01));
        // The side the dialog derived is the one that is kept: Height 10 of a 3 × 7 drawing fills
        // in Width 4, and the drawing opens at 4 × 10, not 4 × 9.
        let k = scale(&sized((3.0, 7.0), f64::from(derived(10.0, 3.0, 7.0)), 10.0)).unwrap();
        assert_eq!(((3.0 * k).round(), (7.0 * k).round()), (4.0, 10.0));
        // The defaults of a drawing with fractional sides open it as it is: 640.49 × 640.51 shows
        // 640 × 641, which scale 1 gives and neither side's own scale does.
        let k = scale(&sized((640.49, 640.51), 640.0, 641.0)).unwrap();
        assert_eq!(((640.49 * k).round(), (640.51 * k).round()), (640.0, 641.0));
        assert!(scale(&DialogFields::new()).is_err());
        assert_eq!(asks("/a/Icon.SVG"), cfg!(not(target_arch = "wasm32")));
        assert!(!asks("/a/icon.png"));
    }

    /// An edit of one side moves the other with it, in whole pixels and in proportion.
    #[test]
    fn an_edited_side_carries_the_other_one_in_proportion() {
        let mut f = sized((3.0, 7.0), 10.4, 7.0);
        keep_proportions(&mut f, WIDTH, HEIGHT);
        assert_eq!((f.number(WIDTH), f.number(HEIGHT)), (Some(10.0), Some(23.0)));
        keep_proportions(&mut f, HEIGHT, WIDTH);
        assert_eq!((f.number(WIDTH), f.number(HEIGHT)), (Some(10.0), Some(23.0)));
        // Nothing to follow without the drawing's size.
        let mut bare = DialogFields::from_pairs([(WIDTH, FieldValue::Number(5.5))]);
        keep_proportions(&mut bare, WIDTH, HEIGHT);
        assert_eq!((bare.number(WIDTH), bare.number(HEIGHT)), (Some(5.5), None));
    }

    /// Cancelling the "Reading …" job opens nothing; only a failed read falls back to the usual
    /// open, which says why.
    #[test]
    fn a_cancelled_read_opens_nothing_and_a_failed_one_falls_back() {
        use photocraft_engine::jobs::{JobEvent, JobId, JobOutcome};
        let dir = std::env::temp_dir().join(format!("pc-svg-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("icon.svg");
        std::fs::write(&path, br#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10"/>"#).unwrap();
        let path = path.to_string_lossy().to_string();
        let event =
            |id: u64, outcome: JobOutcome| JobEvent { id: JobId(id), command: MEASURE_JOB.into(), label: String::new(), document: None, outcome, error: None };
        let mut app = PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services::default());
        // The fallback open on the window thread, so the test sees what it did.
        app.background_jobs = false;
        app.svg_measures.push(Measure { job: JobId(1), path: path.clone(), slot: None, changed: false });
        assert!(on_measure_event(&mut app, &event(1, JobOutcome::Cancelled)));
        assert!(app.svg_measures.is_empty());
        assert!(
            app.session.documents().is_empty() && app.framework.dialogs.open_dialogs().is_empty() && app.ui.status.is_empty(),
            "a cancel opens nothing: {}",
            app.ui.status
        );
        app.svg_measures.push(Measure { job: JobId(2), path, slot: None, changed: false });
        assert!(on_measure_event(&mut app, &event(2, JobOutcome::Failed("x".into()))));
        // The test app has no importer, so the usual open reports that: it was tried.
        assert!(app.ui.status.contains("icon.svg"), "a failed read opens the file the usual way: {}", app.ui.status);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
