//! `VICTORY_STATS=<file.csv>`: one CSV row a second (each count of the
//! frame meter, [`super::Meter`]) with the frame rate, the frame times and
//! where they went. Rows are flushed as written, so the file survives a
//! crash; it is appended to, and a header starts each opening (a presenter
//! made again writes one more, which `tools\stats.ps1` skips). Unset,
//! nothing is opened and the meter keeps no frame times.
//!
//! The columns keep the names and order of the earlier tree's file, so runs
//! compare. What each holds here, where it differs:
//! - `seconds`: since the file was opened; `frames`: presents counted in
//!   the row; `fps`, `avg_ms`: the meter's (frames over the row's span).
//! - `min_ms`, `p50_ms`, `p95_ms`, `max_ms`: of the times between presents
//!   in the row (the first after the file opened is from its opening).
//! - `cpu_prepare_ms`, `gpu_wait_ms`: `SUBMISSION_US` per frame, the
//!   submitting thread preparing submissions and waiting for the card (the
//!   same counters as the frame line's "preparing" and "on the GPU"; not
//!   the F3 panel's SUBMIT BUSY and WAITS FOR GPU, which are other clocks).
//! - `copy_ms`, `copy_mb`, `texture_ms`, `texture_mb`: `PREPARING` per frame
//!   (title memory copies; texture refreshes, MB hashed).
//! - `copy_back_ms`, `copy_back_mb`: `COPY_BACK` per frame (shader writes
//!   compared and copied back into title memory, MB that differed).
//! - `draws`, `dropped`, `indirect`: per frame, as the frame line counts
//!   them (`dropped` does not include the ray-tracing passes the frame line
//!   says were left out on purpose).
//! - `pipelines_making`: pipelines being made at the row.
//! - `card_budget_mb`, `card_used_mb`, `shared_used_mb`: the card's own
//!   memory group's budget and use, and the shared group's use (PC memory
//!   the system moved card data into), MB of 10^6 bytes.
//! - `guard_faults`: always empty here. This tree counts guard faults only
//!   in builds with diagnostics, under its own log line; a plain build has
//!   no counter for them.
//!
//! After those, columns of this tree only (empty unless
//! `VICTORY_CARD_METER=1`, [`super::cardmeter`]): the card's time per frame
//! by kind of list, `card_title_graphics_ms` to `card_copyq_uploads_ms`, then
//! `card_direct_busy_ms` and `card_copyq_busy_ms` (the time some list of
//! the drawing queue, of the copy queues, ran). They are of the second
//! before the row's, as the meter's line is.
//!
//! Last, the card waits per frame ([`super::syncs`], always filled):
//! `sync_title_waits` (the title's barrier group calls, pipeline syncs and
//! legacy barrier calls naming buffers), `sync_recorded` (waits for all
//! earlier work recorded for them), `sync_merged`, `sync_skipped`, then ours:
//! `sync_state_moves`, `sync_clamp_passes`, `sync_place_waits`, `sync_cuts`.
//!
//! After those, the refresh work by buffer class (empty unless
//! `VICTORY_CLASS_METER=1`, `crate::shadow::classmeter`): per class
//! (`bar_ro`, `bar_rw`, `card`, `guarded`, `pc`, `unwatched`, `window`,
//! `placed`) and per frame `cm_<class>_cand`, `_clean`, `_mb`, `_ms`,
//! `_back_mb`, `_wait_ms`, `_air`; then `cm_texture_cand`, `cm_texture_ms`,
//! the flushes, what was written under flight, the card memory charged by
//! class (MB now) and the cap fallbacks since the start.

use std::io::Write;

/// The header, as the earlier tree's file names its columns.
const HEADER: &str = "seconds,frames,fps,avg_ms,min_ms,p50_ms,p95_ms,max_ms,cpu_prepare_ms,gpu_wait_ms,\
copy_ms,copy_mb,texture_ms,texture_mb,copy_back_ms,copy_back_mb,draws,dropped,indirect,pipelines_making,\
card_budget_mb,card_used_mb,shared_used_mb,guard_faults";

/// A second's numbers, per frame unless said ([`StatsFile::row`]).
pub(super) struct Row<'a> {
    pub(super) fps: f64,
    pub(super) avg_ms: f64,
    /// `cpu_prepare_ms` to `indirect`, in the header's order.
    pub(super) per_frame: [f64; 11],
    pub(super) making: u64,
    /// The card's budget and use and the shared memory used, in bytes.
    pub(super) card: Option<[u64; 3]>,
    /// The card's time by kind of list, if measured.
    pub(super) metered: Option<&'a super::cardmeter::Taken>,
}

/// The open file.
pub(super) struct StatsFile {
    out: std::io::BufWriter<std::fs::File>,
    start: std::time::Instant,
}

impl StatsFile {
    /// The file `VICTORY_STATS` names, opened to append and headed; `None`
    /// if unset or not opened (said once in the log).
    pub(super) fn open() -> Option<StatsFile> {
        let path = std::env::var_os("VICTORY_STATS").filter(|p| !p.is_empty())?;
        let shown = std::path::Path::new(&path).display().to_string();
        let file = match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => file,
            Err(e) => {
                tracing::warn!("VICTORY_STATS: cannot open {shown}: {e}");
                return None;
            }
        };
        let mut out = std::io::BufWriter::new(file);
        let _ = writeln!(
            out,
            "{HEADER},{},{},{},{}",
            super::cardmeter::columns(),
            super::syncs::columns(),
            crate::shadow::classmeter::columns(),
            crate::shadow::readprobe::columns()
        );
        let _ = out.flush();
        tracing::info!("VICTORY_STATS: frame stats to {shown}");
        Some(StatsFile { out, start: std::time::Instant::now() })
    }

    /// Writes a row. `frame_ms`: the times between presents in it (sorted
    /// here).
    pub(super) fn row(&mut self, frame_ms: &mut [f64], row: &Row) {
        let line = line(self.start.elapsed().as_secs_f64(), frame_ms, row);
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }
}

/// A row's text, `seconds` into the file.
fn line(seconds: f64, frame_ms: &mut [f64], row: &Row) -> String {
    use std::fmt::Write as _;
    frame_ms.sort_by(f64::total_cmp);
    let pick = |q: f64| match frame_ms.len() {
        0 => 0.0,
        n => frame_ms[((n - 1) as f64 * q).round() as usize],
    };
    let (fps, avg_ms) = (row.fps, row.avg_ms);
    let mut line = format!(
        "{seconds:.1},{},{fps:.2},{avg_ms:.2},{:.2},{:.2},{:.2},{:.2}",
        frame_ms.len(),
        pick(0.0),
        pick(0.5),
        pick(0.95),
        pick(1.0)
    );
    for value in row.per_frame {
        let _ = write!(line, ",{value:.2}");
    }
    let _ = write!(line, ",{}", row.making);
    match row.card {
        Some(card) => {
            for bytes in card {
                let _ = write!(line, ",{:.0}", bytes as f64 / 1e6);
            }
        }
        None => line.push_str(",,,"),
    }
    // guard_faults: no counter in this build.
    line.push(',');
    line.push_str(&super::cardmeter::fields_of(row.metered));
    line.push(',');
    line.push_str(&super::syncs::fields());
    line.push(',');
    line.push_str(&crate::shadow::classmeter::fields());
    line.push(',');
    line.push_str(&crate::shadow::readprobe::fields());
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every row has the header's number of fields, empty ones included,
    /// and the frame times' quantiles come from the sorted times.
    #[test]
    fn rows_match_the_header() {
        assert_eq!(HEADER.split(',').count(), 24);
        let header = format!(
            "{HEADER},{},{},{},{}",
            super::super::cardmeter::columns(),
            super::super::syncs::columns(),
            crate::shadow::classmeter::columns(),
            crate::shadow::readprobe::columns()
        );
        let meter_end = 24 + super::super::cardmeter::columns().split(',').count();
        let columns = header.split(',').count();
        assert!(header.split(',').all(|c| c == c.trim() && !c.is_empty()));
        let row = Row {
            fps: 30.0,
            avg_ms: 33.3,
            per_frame: [1.0; 11],
            making: 2,
            card: Some([8e9 as u64, 5e9 as u64, 4e8 as u64]),
            metered: None,
        };
        let text = line(1.04, &mut [40.0, 30.0, 20.0], &row);
        let fields: Vec<&str> = text.split(',').collect();
        assert_eq!(fields.len(), columns);
        assert_eq!(&fields[..8], ["1.0", "3", "30.00", "33.30", "20.00", "30.00", "40.00", "40.00"]);
        assert_eq!(&fields[19..24], ["2", "8000", "5000", "400", ""]);
        // Without the meter its columns are empty.
        assert!(fields[24..meter_end].iter().all(|f| f.is_empty()));
        let without = Row { card: None, ..row };
        assert_eq!(line(0.0, &mut [], &without).split(',').count(), columns);
    }
}
