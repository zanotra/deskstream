//! HTML between the wire, which carries a document as the Mac's `public.html` does, and
//! Windows' "HTML Format", which wraps the document in a header of byte offsets that mark the
//! whole document and the fragment that was copied.

const START_FRAGMENT: &str = "<!--StartFragment-->";
const END_FRAGMENT: &str = "<!--EndFragment-->";

/// The document in Windows' "HTML Format" data, or None when its header does not add up.
pub fn from_cf_html(data: &[u8]) -> Option<String> {
    let header = header(data)?;
    let range = |start: Option<i64>, end: Option<i64>| {
        let (start, end) = (usize::try_from(start?).ok()?, usize::try_from(end?).ok()?);
        (start <= end && end <= data.len()).then_some(start..end)
    };
    if let Some(document) = range(header.start_html, header.end_html) {
        return String::from_utf8(data[document].to_vec()).ok();
    }
    // StartHTML may be -1 when only the fragment is there.
    let fragment = range(header.start_fragment, header.end_fragment)?;
    let fragment = std::str::from_utf8(&data[fragment]).ok()?;
    Some(format!("<html><body>{fragment}</body></html>"))
}

#[derive(Default)]
struct Header {
    start_html: Option<i64>,
    end_html: Option<i64>,
    start_fragment: Option<i64>,
    end_fragment: Option<i64>,
}

/// The offsets in the description lines that lead the data, up to the first tag.
fn header(data: &[u8]) -> Option<Header> {
    let end = data
        .iter()
        .position(|&byte| byte == b'<')
        .unwrap_or(data.len());
    let text = std::str::from_utf8(&data[..end]).ok()?;
    let mut header = Header::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().parse::<i64>().ok();
        match key.trim() {
            "StartHTML" => header.start_html = value,
            "EndHTML" => header.end_html = value,
            "StartFragment" => header.start_fragment = value,
            "EndFragment" => header.end_fragment = value,
            _ => {}
        }
    }
    (header.start_fragment.is_some() || header.start_html.is_some()).then_some(header)
}

/// `document` in Windows' "HTML Format". The fragment is what the document marks as one, else
/// its body, else all of it.
pub fn to_cf_html(document: &str) -> Vec<u8> {
    let lower = document.to_ascii_lowercase();
    let (html, fragment) = if let (Some(start), Some(end)) =
        (document.find(START_FRAGMENT), document.find(END_FRAGMENT))
        && start + START_FRAGMENT.len() <= end
    {
        (document.to_owned(), (start + START_FRAGMENT.len(), end))
    } else if let Some(body) = lower.find("<body")
        && let Some(open_end) = lower[body..].find('>').map(|at| body + at + 1)
    {
        let close = lower[open_end..]
            .find("</body")
            .map_or(document.len(), |at| open_end + at);
        let html = format!(
            "{}{START_FRAGMENT}{}{END_FRAGMENT}{}",
            &document[..open_end],
            &document[open_end..close],
            &document[close..]
        );
        let start = open_end + START_FRAGMENT.len();
        (html, (start, start + (close - open_end)))
    } else {
        let html = format!("<html><body>{START_FRAGMENT}{document}{END_FRAGMENT}</body></html>");
        let start = "<html><body>".len() + START_FRAGMENT.len();
        (html, (start, start + document.len()))
    };
    // Fixed-width numbers, so the header's length does not depend on them.
    let describe = |start_html: usize, end_html: usize, start: usize, end: usize| {
        format!(
            "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\n\
             StartFragment:{start:010}\r\nEndFragment:{end:010}\r\n"
        )
    };
    let prefix = describe(0, 0, 0, 0).len();
    let header = describe(
        prefix,
        prefix + html.len(),
        prefix + fragment.0,
        prefix + fragment.1,
    );
    let mut data = header.into_bytes();
    data.extend_from_slice(html.as_bytes());
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fragment(data: &[u8]) -> &str {
        let header = header(data).unwrap();
        let (start, end) = (
            header.start_fragment.unwrap() as usize,
            header.end_fragment.unwrap() as usize,
        );
        std::str::from_utf8(&data[start..end]).unwrap()
    }

    #[test]
    fn a_document_round_trips_with_its_body_as_the_fragment() {
        let document = "<html><head><meta charset=\"utf-8\"></head><BODY class=x><p>Grüße <b>bold</b></p></BODY></html>";
        let data = to_cf_html(document);
        assert!(data.starts_with(b"Version:0.9\r\nStartHTML:"));
        assert_eq!(fragment(&data), "<p>Grüße <b>bold</b></p>");
        let back = from_cf_html(&data).unwrap();
        assert_eq!(
            back.replace(START_FRAGMENT, "").replace(END_FRAGMENT, ""),
            document
        );
    }

    #[test]
    fn marked_fragments_and_bare_markup_keep_their_text() {
        let marked =
            format!("<html><body><div>{START_FRAGMENT}<i>x</i>{END_FRAGMENT}</div></body></html>");
        assert_eq!(fragment(&to_cf_html(&marked)), "<i>x</i>");
        assert_eq!(from_cf_html(&to_cf_html(&marked)).unwrap(), marked);
        let bare = "<span>just this</span>";
        assert_eq!(fragment(&to_cf_html(bare)), bare);
    }

    #[test]
    fn what_a_browser_puts_on_the_windows_clipboard_reads() {
        // As Chrome writes it, with only the fragment's offsets right and StartHTML missing.
        let html = "<html><body>\r\n<!--StartFragment--><a href=\"https://example.com\">link</a><!--EndFragment-->\r\n</body></html>";
        let head = |start: usize, end: usize| {
            format!(
                "Version:0.9\r\nStartHTML:-1\r\nEndHTML:-1\r\nStartFragment:{start:010}\r\nEndFragment:{end:010}\r\nSourceURL:https://example.com/\r\n"
            )
        };
        let prefix = head(0, 0).len();
        let start = prefix + html.find(START_FRAGMENT).unwrap() + START_FRAGMENT.len();
        let end = prefix + html.find(END_FRAGMENT).unwrap();
        let mut data = head(start, end).into_bytes();
        data.extend_from_slice(html.as_bytes());
        data.push(0);
        assert_eq!(
            from_cf_html(crate::text::until_nul(&data)).unwrap(),
            "<html><body><a href=\"https://example.com\">link</a></body></html>"
        );
    }

    #[test]
    fn a_header_that_does_not_add_up_reads_as_nothing() {
        assert!(from_cf_html(b"<html>no header</html>").is_none());
        assert!(
            from_cf_html(b"Version:0.9\r\nStartFragment:900\r\nEndFragment:950\r\n<p>").is_none()
        );
    }
}
