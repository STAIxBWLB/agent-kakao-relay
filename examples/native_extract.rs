//! Dev tool: run the native extractor on a saved `agent-kakao-driver read` dump.
//! `cargo run --example native_extract -- <dump.json> [limit]`
use agent_kakao_relay::native::{extract_messages, parse_dump};

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .expect("usage: native_extract <dump.json> [limit]");
    let limit: u32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(30);
    let json = std::fs::read_to_string(&path).expect("cannot read dump");
    let dump = parse_dump(&json).expect("invalid dump");
    let out = extract_messages(&dump, limit);
    println!(
        "chat={} rows={} messages={}",
        out.chat,
        dump.rows.len(),
        out.messages.len()
    );
    for (i, m) in out.messages.iter().enumerate() {
        println!(
            "{i:3} {:<12} {:<10} {} img={} att={} link={} | {}",
            m.date.as_deref().unwrap_or("-"),
            m.time_raw,
            m.author,
            m.image_count,
            m.attachment_count,
            m.link_count,
            m.body
                .replace('\n', "\\n")
                .chars()
                .take(60)
                .collect::<String>()
        );
    }
}
