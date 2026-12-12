//! Logs, kept on every system: the program log (one per computer, in the program's log
//! folder, with what each session did and what went wrong), and a conversion log beside
//! each manifest (what one run did, so whoever gets the videos can see how they were made).
//! A window program on Windows has no terminal, so without these its messages are lost.

use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The program log's name in its folder; the one before it is kept as [`OLD_NAME`].
pub const LOG_NAME: &str = "mcap2mp4.log";
pub const OLD_NAME: &str = "mcap2mp4.old.log";

/// The conversion log's name, beside `video_manifest.csv`.
pub const CONVERSION_LOG_NAME: &str = "mcap2mp4.log";

/// Past this size the program log is moved aside when the program starts, so at most about
/// twice this is kept.
const MAX_BYTES: u64 = 5_000_000;

static PROGRAM_LOG: Mutex<Option<File>> = Mutex::new(None);

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn stamp() -> String {
    crate::timeutil::exact(now())
}

/// The program, its version and the system it runs on, for the head of a log.
pub fn about() -> String {
    format!(
        "mcap2mp4 {} on {} {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// Starts the program log in `folder`, moving a large one aside first, and logs crashes
/// there too. Writing to the log never stops the program: if the folder cannot be
/// written, there is simply no log.
pub fn start(folder: &Path) {
    let path = folder.join(LOG_NAME);
    let opened = std::fs::create_dir_all(folder).and_then(|()| {
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_BYTES) {
            std::fs::rename(&path, folder.join(OLD_NAME))?;
        }
        OpenOptions::new().create(true).append(true).open(&path)
    });
    let Ok(file) = opened else {
        return;
    };
    *PROGRAM_LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
    line(&format!("session started: {}", about()));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        line(&format!("crashed: {info}"));
        previous(info);
    }));
}

/// Adds one line to the program log, with the time (UTC).
pub fn line(text: &str) {
    let mut log = PROGRAM_LOG.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(file) = log.as_mut() {
        for part in text.lines() {
            let _ = writeln!(file, "{} {part}", stamp());
        }
        let _ = file.flush();
    }
}

/// What one conversion said, written beside its manifest when it ends.
pub struct ConversionLog {
    lines: Vec<String>,
}

impl ConversionLog {
    /// Starts a log of a conversion of `inputs` with the options described.
    pub fn new(inputs: &[PathBuf], options: &str) -> Self {
        let mut lines = vec![format!("== {} {}", stamp(), about())];
        lines.extend(inputs.iter().map(|p| format!("input: {}", p.display())));
        lines.push(format!("options: {options}"));
        Self { lines }
    }

    pub fn add(&mut self, text: &str) {
        self.lines.extend(text.lines().map(str::to_string));
    }

    /// Ends the log with `outcome` and adds it to the conversion log in `out_dir`, after
    /// any earlier runs into the same folder.
    pub fn finish(mut self, out_dir: &Path, outcome: &str) -> Result<()> {
        self.lines.push(format!("result: {outcome}"));
        self.lines.push(String::new());
        let path = out_dir.join(CONVERSION_LOG_NAME);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("cannot write {}", path.display()))?;
        file.write_all(self.lines.join("\n").as_bytes())?;
        file.write_all(b"\n")?;
        Ok(())
    }
}

/// Writes a zip archive at `out` holding each `(name, contents)`, compressed. Files that
/// open as "compressed folders" on Windows and with a double-click on macOS and Linux.
pub fn write_zip(out: &Path, entries: &[(String, Vec<u8>)]) -> Result<()> {
    use flate2::write::DeflateEncoder;
    let mut zip = Vec::new();
    let mut central = Vec::new();
    // MS-DOS time and date, which zip keeps for each entry: now, in UTC.
    let (time, date) = {
        let utc =
            chrono::DateTime::from_timestamp((now() / 1_000_000_000) as i64, 0).unwrap_or_default();
        use chrono::{Datelike, Timelike};
        let time = ((utc.hour() << 11) | (utc.minute() << 5) | (utc.second() / 2)) as u16;
        let date =
            ((((utc.year() - 1980).max(0) as u32) << 9) | (utc.month() << 5) | utc.day()) as u16;
        (time, date)
    };
    for (name, contents) in entries {
        let mut encoder = DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(contents)?;
        let packed = encoder.finish()?;
        let crc = crc32fast::hash(contents);
        let offset = u32::try_from(zip.len()).context("the logs are too large to zip")?;
        let name = name.as_bytes();
        let sizes = |out: &mut Vec<u8>| -> Result<()> {
            out.extend(crc.to_le_bytes());
            out.extend(u32::try_from(packed.len())?.to_le_bytes());
            out.extend(u32::try_from(contents.len())?.to_le_bytes());
            out.extend((name.len() as u16).to_le_bytes());
            Ok(())
        };
        // Local header: version 2.0, flag bit 11 (UTF-8 names), deflate.
        zip.extend(0x0403_4b50u32.to_le_bytes());
        zip.extend([20, 0, 0, 8, 8, 0]);
        zip.extend(time.to_le_bytes());
        zip.extend(date.to_le_bytes());
        sizes(&mut zip)?;
        zip.extend(0u16.to_le_bytes());
        zip.extend(name);
        zip.extend(&packed);
        // Its central directory entry.
        central.extend(0x0201_4b50u32.to_le_bytes());
        central.extend([20, 0, 20, 0, 0, 8, 8, 0]);
        central.extend(time.to_le_bytes());
        central.extend(date.to_le_bytes());
        sizes(&mut central)?;
        central.extend([0u8; 12]); // extra, comment, disk, internal and external attributes
        central.extend(offset.to_le_bytes());
        central.extend(name);
    }
    let start = u32::try_from(zip.len()).context("the logs are too large to zip")?;
    let count = u16::try_from(entries.len()).context("too many files to zip")?;
    let central_len = u32::try_from(central.len())?;
    zip.extend(central);
    zip.extend(0x0605_4b50u32.to_le_bytes());
    zip.extend([0u8; 4]);
    zip.extend(count.to_le_bytes());
    zip.extend(count.to_le_bytes());
    zip.extend(central_len.to_le_bytes());
    zip.extend(start.to_le_bytes());
    zip.extend(0u16.to_le_bytes());
    let partial = out.with_extension("partial");
    std::fs::write(&partial, zip).with_context(|| format!("cannot write {}", out.display()))?;
    std::fs::rename(&partial, out).with_context(|| format!("cannot write {}", out.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversion_log_adds_each_run_after_the_last() {
        let dir = tempfile::tempdir().unwrap();
        for run in ["first", "second"] {
            let mut log = ConversionLog::new(&[PathBuf::from("/in/a.mcap")], "copy");
            log.add(&format!("{run} line"));
            log.finish(dir.path(), "1 video(s) written").unwrap();
        }
        let text = std::fs::read_to_string(dir.path().join(CONVERSION_LOG_NAME)).unwrap();
        assert_eq!(text.matches("== ").count(), 2, "{text}");
        assert!(text.find("first line").unwrap() < text.find("second line").unwrap());
        assert!(text.contains("input: /in/a.mcap") && text.contains("result: 1 video(s) written"));
    }

    #[test]
    fn a_zip_holds_each_file_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("logs.zip");
        let big = "a line that repeats\n".repeat(5000);
        write_zip(
            &out,
            &[
                ("mcap2mp4.log".into(), big.clone().into_bytes()),
                ("settings.json".into(), b"{}".to_vec()),
            ],
        )
        .unwrap();
        let bytes = std::fs::read(&out).unwrap();
        assert!(
            bytes.len() < big.len() / 10,
            "compressed: {} bytes",
            bytes.len()
        );
        // Read it back the way an unzipper does: from the central directory at the end.
        let end = bytes.len() - 22;
        assert_eq!(&bytes[end..end + 4], &0x0605_4b50u32.to_le_bytes());
        let count = u16::from_le_bytes([bytes[end + 10], bytes[end + 11]]);
        let mut at = u32::from_le_bytes(bytes[end + 16..end + 20].try_into().unwrap()) as usize;
        let mut found = Vec::new();
        for _ in 0..count {
            let field =
                |o: usize| u32::from_le_bytes(bytes[at + o..at + o + 4].try_into().unwrap());
            let (crc, packed) = (field(16), field(20) as usize);
            let name_len = u16::from_le_bytes([bytes[at + 28], bytes[at + 29]]) as usize;
            let name = String::from_utf8(bytes[at + 46..at + 46 + name_len].to_vec()).unwrap();
            let local = field(42) as usize;
            let local_name = u16::from_le_bytes([bytes[local + 26], bytes[local + 27]]) as usize;
            let data = &bytes[local + 30 + local_name..local + 30 + local_name + packed];
            let mut contents = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::DeflateDecoder::new(data), &mut contents)
                .unwrap();
            assert_eq!(crc32fast::hash(&contents), crc, "{name}");
            found.push((name, contents.len()));
            at += 46 + name_len;
        }
        assert_eq!(
            found,
            [
                ("mcap2mp4.log".to_string(), big.len()),
                ("settings.json".to_string(), 2)
            ]
        );
    }
}
