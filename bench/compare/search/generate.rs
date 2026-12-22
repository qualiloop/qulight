use qulight_store::{Engine, SpanRecord, StoreConfig};
use std::path::PathBuf;
fn random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out = PathBuf::from(&args[1]);
    let count: u64 = args[2].parse().unwrap();
    let today: u64 = args[3].parse().unwrap();
    let days = 30;
    let mut cfg = StoreConfig::new(out.join("store"), out.join("wal"));
    cfg.background = false;
    let (e, _) = Engine::open(cfg).unwrap();
    let abc = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = 4212121;
    for d in 0..days {
        let day = today / 86400 - days + d;
        let first = count * d / days;
        let end = count * (d + 1) / days;
        let mut batch = Vec::new();
        for j in first..end {
            let start = (day * 86400) * 1_000_000_000 + (j - first) * 200_000_000;
            let id = ((random(&mut rng) as u128) << 64) | ((j + 1) as u128);
            let code: String = (0..24)
                .map(|_| abc[(random(&mut rng) % 62) as usize] as char)
                .collect();
            if j == first + (end - first) / 2 {
                println!(
                    "day={day} id={id:032x} needle={} shorter={}",
                    &code[9..17],
                    &code[9..14]
                );
            }
            let action = if j % 5 == 0 { "error" } else { "response" };
            let body = format!(
                r#"{{"parts":[{{"text":"Please check the {action} for request {code} in the latest batch of customer orders. Summarize the outcome.","type":"text"}}],"role":"user","t":"in"}}"#
            );
            batch.push(SpanRecord {
                trace_id: id.to_be_bytes(),
                span_id: (j + 1).to_be_bytes(),
                name: "chat".into(),
                model: "synthetic".into(),
                kind: "llm".into(),
                start,
                end: start + 50_000_000,
                attrs: "{}".into(),
                items: vec![body.into_bytes()],
                ..Default::default()
            });
            if batch.len() == 1000 || j + 1 == end {
                e.append(1, start, std::mem::take(&mut batch)).unwrap();
            }
        }
        e.flush().unwrap();
        assert!(e.seal(1, day as u32).unwrap());
        println!("sealed={day} count={end}");
    }
    e.close().unwrap();
}
