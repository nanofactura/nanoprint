//! UUIDs as text, `0000180f-0000-1000-8000-00805f9b34fb`: how Bluetooth names services, and macOS
//! the devices.

/// The lengths of its groups of digits.
const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];

pub fn text(uuid: u128) -> String {
    let digits = format!("{uuid:032x}");
    let mut rest = digits.as_str();
    GROUPS
        .map(|length| {
            let (group, more) = rest.split_at(length);
            rest = more;
            group
        })
        .join("-")
}

pub fn parse(text: &str) -> Option<u128> {
    let groups: Vec<_> = text.split('-').collect();
    let right = groups.iter().map(|group| group.len()).eq(GROUPS)
        // Checked first: `from_str_radix` also takes a sign.
        && text.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    if !right {
        return None;
    }
    u128::from_str_radix(&groups.concat(), 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_it_writes() {
        const UUID: u128 = 0x0000_18f0_0000_1000_8000_0080_5f9b_34fb;
        assert_eq!(text(UUID), "000018f0-0000-1000-8000-00805f9b34fb");
        assert_eq!(parse(&text(UUID)), Some(UUID));
        assert_eq!(parse("000018F0-0000-1000-8000-00805F9B34FB"), Some(UUID));
        for text in [
            "",
            "18f0",
            "000018f000001000800000805f9b34fb",
            "000018f0-0000-1000-8000-00805f9b34f",
            "+00018f0-0000-1000-8000-00805f9b34fb",
            "000018f0-0000-1000-8000-00805f9b34fg",
            "000018f-00000-1000-8000-00805f9b34fb",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
