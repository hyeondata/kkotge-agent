//! Server-Sent Events 파서.
//!
//! 네트워크 청크는 이벤트 경계나 UTF-8 문자 경계와 무관하게 잘려 오므로, 바이트를 모아 두었다가
//! 빈 줄(이벤트 끝)이 나왔을 때만 디코딩한다.

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SseEvent {
    /// `event:` 필드. 없으면 빈 문자열.
    pub event: String,
    /// `data:` 줄들을 `\n` 으로 이은 것.
    pub data: String,
}

#[derive(Debug, Default)]
pub struct SseParser {
    buf: Vec<u8>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// 청크를 넣고 완성된 이벤트를 꺼낸다.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend(chunk.iter().copied().filter(|b| *b != b'\r'));
        let mut events = Vec::new();
        while let Some(pos) = find(&self.buf, b"\n\n") {
            let block: Vec<u8> = self.buf.drain(..pos + 2).collect();
            if let Some(ev) = parse_block(&block[..pos]) {
                events.push(ev);
            }
        }
        events
    }

    /// 스트림이 빈 줄 없이 끝났을 때 남은 이벤트.
    pub fn finish(&mut self) -> Option<SseEvent> {
        let block = std::mem::take(&mut self.buf);
        parse_block(&block)
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn parse_block(block: &[u8]) -> Option<SseEvent> {
    let text = String::from_utf8_lossy(block);
    let mut ev = SseEvent::default();
    let mut has_data = false;
    for line in text.split('\n') {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => ev.event = value.to_string(),
            "data" => {
                if has_data {
                    ev.data.push('\n');
                }
                ev.data.push_str(value);
                has_data = true;
            }
            _ => {}
        }
    }
    (has_data || !ev.event.is_empty()).then_some(ev)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_split_chunks_and_crlf() {
        let mut p = SseParser::new();
        assert!(p.push(b"event: a\r\nda").is_empty());
        let evs = p.push(b"ta: {\"x\":1}\r\n\r\ndata: two\ndata: lines\n\n: comment\n\n");
        assert_eq!(
            evs,
            vec![
                SseEvent { event: "a".into(), data: "{\"x\":1}".into() },
                SseEvent { event: String::new(), data: "two\nlines".into() },
            ]
        );
    }

    #[test]
    fn utf8_split_across_chunks() {
        let bytes = "data: 한글\n\n".as_bytes();
        let mut p = SseParser::new();
        let (a, b) = bytes.split_at(8); // '한' 중간에서 자름
        assert!(p.push(a).is_empty());
        assert_eq!(p.push(b)[0].data, "한글");
    }

    #[test]
    fn finish_flushes_trailing_event() {
        let mut p = SseParser::new();
        assert!(p.push(b"data: [DONE]").is_empty());
        assert_eq!(p.finish().unwrap().data, "[DONE]");
    }
}
