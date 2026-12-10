//! Output file names. Camera names always come from the recording itself.

/// Makes a string safe to use as a file name on Windows, macOS and Linux.
pub fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Windows refuses these as file names, with or without an extension.
const RESERVED: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

/// Turns a name made from a recording's file name into one every system accepts as a file
/// name: never empty, never hidden by a leading dot, never a name Windows keeps for itself.
fn usable(stem: String) -> String {
    let stem = stem.trim_start_matches('.');
    let head = stem.split('.').next().unwrap_or_default();
    if stem.is_empty() {
        "unnamed".to_string()
    } else if RESERVED.iter().any(|r| head.eq_ignore_ascii_case(r)) {
        format!("{head}_{}", &stem[head.len()..])
    } else {
        stem.to_string()
    }
}

/// The label shown and used for a camera: its topic name without the `_video` ending.
pub fn camera_label(topic: &str) -> &str {
    topic.strip_suffix("_video").unwrap_or(topic)
}

/// `camera10_2026-07-06T19:27:55.447338732+00:00.mcap` -> `camera10_2026-07-06T19-27-55Z`
///
/// The time in a recording's file name is UTC. Fractions of a second and the offset are
/// dropped. A name that does not follow the pattern is only made file-name safe.
pub fn output_base(file_name: &str) -> String {
    usable(dated_base(file_name))
}

fn dated_base(file_name: &str) -> String {
    let stem = file_name.strip_suffix(".mcap").unwrap_or(file_name);
    let bytes = stem.as_bytes();
    let digits = |s: &[u8]| s.iter().all(u8::is_ascii_digit);
    // Copies of recordings often have ':' replaced, so '_' and '-' are accepted too.
    let separator = |c: u8| matches!(c, b':' | b'_' | b'-');
    for i in 1..bytes.len() {
        let rest = &bytes[i..];
        let matches = rest.len() >= 20
            && rest[0] == b'_'
            && digits(&rest[1..5])
            && rest[5] == b'-'
            && digits(&rest[6..8])
            && rest[8] == b'-'
            && digits(&rest[9..11])
            && rest[11] == b'T'
            && digits(&rest[12..14])
            && separator(rest[14])
            && digits(&rest[15..17])
            && separator(rest[17])
            && digits(&rest[18..20]);
        if matches {
            return format!(
                "{}_{}T{}-{}-{}Z",
                sanitize(&stem[..i]),
                &stem[i + 1..i + 11],
                &stem[i + 12..i + 14],
                &stem[i + 15..i + 17],
                &stem[i + 18..i + 20],
            );
        }
    }
    sanitize(stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_name_becomes_a_portable_utc_name() {
        assert_eq!(
            output_base("camera10_2026-07-06T19:27:55.447338732+00:00.mcap"),
            "camera10_2026-07-06T19-27-55Z"
        );
    }

    #[test]
    fn copies_with_replaced_colons_are_recognised() {
        assert_eq!(
            output_base("camera7_2026-08-24T03_46_32.524104617+00_00.mcap"),
            "camera7_2026-08-24T03-46-32Z"
        );
    }

    #[test]
    fn prefix_with_underscores_keeps_everything_before_the_date() {
        assert_eq!(
            output_base("a_b_2026-01-02T03:04:05Z.mcap"),
            "a_b_2026-01-02T03-04-05Z"
        );
    }

    #[test]
    fn other_names_are_only_made_safe() {
        assert_eq!(output_base("my recording: 1.mcap"), "my-recording--1");
        assert_eq!(
            output_base("2026-01-02T03:04:05.mcap"),
            "2026-01-02T03-04-05"
        );
    }

    #[test]
    fn names_windows_reserves_or_that_are_empty_get_a_usable_form() {
        assert_eq!(output_base("con.mcap"), "con_");
        assert_eq!(output_base("NUL.mcap"), "NUL_");
        assert_eq!(output_base("com1.old.mcap"), "com1_.old");
        assert_eq!(output_base("console.mcap"), "console");
        assert_eq!(output_base(".mcap"), "unnamed");
        assert_eq!(output_base("..hidden.mcap"), "hidden");
    }

    #[test]
    fn camera_label_drops_the_video_ending() {
        assert_eq!(camera_label("camera2_thermal_video"), "camera2_thermal");
        assert_eq!(camera_label("front"), "front");
    }
}
