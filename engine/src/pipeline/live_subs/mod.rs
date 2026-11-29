//! A film's own text subtitles burned in live (spec 2026-11-29 §A), without reading the
//! whole source first (for a torrent that would be the whole download).
//!
//! A sidecar ffmpeg reads only the chosen subtitle stream of the clip's source from the
//! clip's position on and writes its cues to a pipe ([`run::sidecar_args`]); the cues are
//! read as they come ([`cues::CueParser`]) into a [`cues::CueTimeline`]. The clip's ffmpeg
//! draws two lines with `drawtext` (`reload=1`, `expansion=none`) from two files in its
//! folder ([`layout::SubtitleLayout::filter`]); the engine writes the cue of the clip's
//! current output time (ffmpeg's `-progress` `out_time`, [`run::ClipClock`]) into them,
//! wrapped to fit ([`layout::wrap`]), empty between cues; a cue goes to the pair of files
//! drawn with a font that has its script ([`fonts`]).
//!
//! A seek or a restart is a new clip with its own sidecar from the new position; the sidecar
//! ends with its clip ([`run::LiveSubsRun`]). Picture subtitles are not here: ffmpeg lays
//! them over the picture itself.

pub mod cues;
pub mod fonts;
pub mod layout;
pub mod run;

pub use cues::{Cue, CueFormat, CueParser, CueTimeline};
pub use fonts::{Script, script_of, slot_for, slot_scripts};
pub use layout::{BOTTOM_FILE, FontArg, SubtitleLayout, TOP_FILE, slot_files, wrap};
pub use run::{
    ClipClock, LiveSubsJob, LiveSubsRun, Sidecar, filter_lead_s, prepare_files, prepare_slots,
    sidecar_args, sidecar_args_offset, start, write_lines, write_slot,
};

#[cfg(test)]
mod real_tests;
#[cfg(test)]
mod tests;
