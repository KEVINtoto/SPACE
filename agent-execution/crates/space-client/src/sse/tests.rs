use futures_util::{TryStreamExt, stream};

use super::*;

#[tokio::test]
async fn reads_fragmented_sse_and_discards_uncommitted_exit_at_eof() {
    // Native frame data is JSON, independently of SSE's event name. Comments,
    // CR/LF split across chunks, and multiline data must not affect parsing.
    let chunks = [
        "\u{feff}: keepalive\r",
        "\n\r\nid: 7\r\nevent: stdout\r\ndata: {\"type\": \"stdout\",\r\n",
        "data: \"seq\":1,\"data_base64\":\"aGk=\"}\r\n\r\n",
        "id: 8\ndata: {\"type\":\"process_exited\",\"process_id\":\"proc_test\",\"exit_code\":0,\"status\":\"exited\"}",
    ];
    let events: Vec<_> = parse_events(stream::iter(
        chunks.map(|s| Ok(Bytes::from_static(s.as_bytes()))),
    ))
    .try_collect()
    .await
    .unwrap();
    assert_eq!(
        events,
        [CommandEvent {
            id: Some("7".to_owned()),
            frame: ServerFrame::Stdout {
                seq: 1,
                data: b"hi".to_vec()
            },
        }]
    );
}
