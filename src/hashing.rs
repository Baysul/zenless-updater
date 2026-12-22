//! MD5 digests, kept as bytes instead of text.
pub type Md5 = [u8; 16];

pub fn parse(hash: &str) -> Option<Md5> {
    let digits = hash.as_bytes();
    if digits.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (byte, pair) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
        let high = char::from(pair[0]).to_digit(16)?;
        let low = char::from(pair[1]).to_digit(16)?;
        *byte = u8::try_from(high * 16 + low).ok()?;
    }
    Some(bytes)
}

pub fn hex(hash: &Md5) -> String {
    format!("{:x}", md5::Digest(*hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_digests_parse_in_either_case_and_reject_other_text() {
        let digest = md5::compute(b"abc").0;
        assert_eq!(parse(&hex(&digest)), Some(digest));
        assert_eq!(parse(&hex(&digest).to_uppercase()), Some(digest));
        assert_eq!(parse("900150983cd24fb0d6963f7d28e17f7"), None);
        assert_eq!(parse("900150983cd24fb0d6963f7d28e17f7g"), None);
        assert_eq!(parse("+0150983cd24fb0d6963f7d28e17f720"), None);
    }
}
