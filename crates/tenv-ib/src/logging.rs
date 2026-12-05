//! TWS traffic log support (`--log-tws`): account ids are masked before anything is written.
//!
//! IB account ids look like `DU1234567` (paper), `U1234567` (live), `DF…` / `F…` (advisor
//! master), `I…` (IBroker); they appear in the handshake (managed accounts) and in account
//! related messages. Every whole word made of such a prefix and at least five digits is replaced
//! by the prefix and `*****`.

use std::borrow::Cow;
use std::io::{self, Write};

/// Account-id prefixes (longest first).
const PREFIXES: &[&str] = &["DU", "DF", "DI", "U", "F", "I"];
/// Least digits after the prefix for a word to count as an account id.
const MIN_DIGITS: usize = 5;

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The masked form of `word` if it is an account id.
fn mask_word(word: &str) -> Option<String> {
    let upper = word.to_ascii_uppercase();
    PREFIXES.iter().find_map(|p| {
        let rest = upper.strip_prefix(p)?;
        // Some ids carry a trailing letter (e.g. `DU1234567A` sub-accounts are not used, but
        // allow one).
        let digits = rest.trim_end_matches(|c: char| c.is_ascii_uppercase());
        let ok = digits.len() >= MIN_DIGITS
            && digits.bytes().all(|b| b.is_ascii_digit())
            && rest.len() - digits.len() <= 1;
        ok.then(|| format!("{}*****", &word[..p.len()]))
    })
}

/// `text` with IB account ids masked.
pub fn mask_account_ids(text: &str) -> Cow<'_, str> {
    let mut out: Option<String> = None;
    let mut last = 0;
    let mut start = None;
    let mut iter = text.char_indices().peekable();
    // The character after a backslash belongs to an escape sequence of `Debug`-formatted
    // strings (`ibapi` logs raw messages as `"1\0DU1234567\0"`), not to the following word.
    let mut escaped = false;
    while let Some((i, c)) = iter.next() {
        let word = if std::mem::take(&mut escaped) {
            false
        } else {
            escaped = c == '\\';
            is_word_char(c)
        };
        match (start, word) {
            (None, true) => start = Some(i),
            (Some(s), false) => {
                if let Some(m) = mask_word(&text[s..i]) {
                    let o = out.get_or_insert_with(String::new);
                    o.push_str(&text[last..s]);
                    o.push_str(&m);
                    last = i;
                }
                start = None;
            }
            _ => {}
        }
        if iter.peek().is_none() {
            if let Some(s) = start {
                if word {
                    if let Some(m) = mask_word(&text[s..]) {
                        let o = out.get_or_insert_with(String::new);
                        o.push_str(&text[last..s]);
                        o.push_str(&m);
                        last = text.len();
                    }
                }
            }
        }
    }
    match out {
        Some(mut o) => {
            o.push_str(&text[last..]);
            Cow::Owned(o)
        }
        None => Cow::Borrowed(text),
    }
}

/// A writer that masks account ids in everything written through it. Each `write` call is
/// masked on its own; `tracing_subscriber`'s formatter writes one whole event per call, so ids
/// are never split.
#[derive(Debug)]
pub struct MaskingWriter<W> {
    inner: W,
}

impl<W: Write> MaskingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner }
    }
}

impl<W: Write> Write for MaskingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        self.inner
            .write_all(mask_account_ids(&text).as_bytes())
            .map(|()| buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_account_ids() {
        assert_eq!(
            mask_account_ids("managed accounts: DU1234567,U7654321;DF12345 F98765"),
            "managed accounts: DU*****,U*****;DF***** F*****"
        );
        assert_eq!(mask_account_ids("acct=du1234567."), "acct=du*****.");
        assert_eq!(mask_account_ids("DU1234567"), "DU*****");
        assert_eq!(mask_account_ids("I12345678 end"), "I***** end");
        // Not account ids: too few digits, other words, numbers, symbols.
        for keep in [
            "U123 code 2104 USD",
            "AAPL 265598 NASDAQ",
            "server version 213",
            "UNH UBER F IBM",
            "U12345X9",
            "",
        ] {
            assert_eq!(mask_account_ids(keep), keep);
            assert!(matches!(mask_account_ids(keep), Cow::Borrowed(_)));
        }
        assert_eq!(mask_account_ids("ü DU12345 ü"), "ü DU***** ü");
    }

    #[test]
    fn masks_account_ids_in_debug_formatted_messages() {
        // `ibapi` logs incoming text messages as `debug!("<- {raw:?}")`: fields are separated
        // by NULs, which `Debug` writes as `\0`, so an id directly follows a `0`.
        let managed_accounts = format!("<- {:?}", "1\0DU1234567,DU7654321\0");
        assert_eq!(managed_accounts, r#"<- "1\0DU1234567,DU7654321\0""#);
        assert_eq!(
            mask_account_ids(&managed_accounts),
            r#"<- "1\0DU*****,DU*****\0""#
        );
        assert_eq!(
            mask_account_ids(r#""U7654321\nF12345\tI123456\u{1}DU12345\\DF12345""#),
            r#""U*****\nF*****\tI*****\u{1}DU*****\\DF*****""#
        );
    }

    #[test]
    fn writer_masks_each_write() {
        let mut w = MaskingWriter::new(Vec::new());
        w.write_all(b"connected, accounts DU1234567\n").unwrap();
        w.flush().unwrap();
        assert_eq!(
            String::from_utf8(w.inner).unwrap(),
            "connected, accounts DU*****\n"
        );
    }
}
