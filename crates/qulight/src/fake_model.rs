//! An opt-in local fixture. No SDK, credentials, forwarding or application data on disk.
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = r#"Usage: qulight fake-model [OPTIONS]

Serve synthetic OpenAI Chat Completions, Responses and Anthropic Messages on
127.0.0.1. Use dummy keys and mock every tool in the app before testing.
The app can execute a requested tool. This server never executes it.

  --port N            Local port (default 0, assigned automatically)
  --tool NAME         Request a matching declared tool before answering
  --tool-args JSON    JSON object for that tool (default {"query":"synthetic test"})
  --reply TEXT        Synthetic final answer
  --script FILE       JSON array of steps, one per HTTP request (including retries).
                      Each step sets reply, tool and optional args, or fail.
                      Exhaustion returns HTTP 400. Use synthetic data only.
  --fail CODE         Simulate an HTTP error (400 to 599)
  --requests N        Stop after N requests (default until Ctrl+C)
"#;

#[derive(Default)]
struct Options {
    port: u16,
    tool: Option<String>,
    args: Value,
    fail: Option<u16>,
    limit: Option<usize>,
    reply: Option<String>,
    script: Vec<Value>,
}

fn options(args: &[String]) -> Option<Options> {
    let mut opt = Options {
        args: json!({"query":"synthetic test"}),
        ..Options::default()
    };
    for pair in args.chunks(2) {
        let value = pair.get(1)?;
        match pair[0].as_str() {
            "--reply" => opt.reply = Some(value.clone()),
            "--script" => {
                let mut data = Vec::new();
                std::fs::File::open(value)
                    .ok()?
                    .take(1024 * 1024 + 1)
                    .read_to_end(&mut data)
                    .ok()?;
                if data.len() > 1024 * 1024 {
                    return None;
                }
                opt.script = serde_json::from_slice(&data).ok()?;
                if opt.script.is_empty() || !opt.script.iter().all(valid_step) {
                    return None;
                }
            }
            "--port" => opt.port = value.parse().ok()?,
            "--requests" => opt.limit = Some(value.parse().ok().filter(|n| *n > 0)?),
            "--fail" => opt.fail = Some(value.parse().ok().filter(|n| (400..600).contains(n))?),
            "--tool"
                if !value.is_empty()
                    && value.len() <= 64
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)) =>
            {
                opt.tool = Some(value.clone());
            }
            "--tool-args" => {
                opt.args = serde_json::from_str::<Value>(value)
                    .ok()
                    .filter(Value::is_object)?;
            }
            _ => return None,
        }
    }
    if !opt.script.is_empty() && (opt.reply.is_some() || opt.tool.is_some() || opt.fail.is_some()) {
        return None;
    }
    Some(opt)
}

fn valid_step(v: &Value) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    match (v["reply"].as_str(), v["tool"].as_str(), v["fail"].as_u64()) {
        (Some(_), None, None) => obj.len() == 1,
        (None, Some(tool), None) => {
            !tool.is_empty()
                && tool.len() <= 64
                && tool
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
                && (obj.len() == 1 || (obj.len() == 2 && v["args"].is_object()))
        }
        (None, None, Some(code)) => obj.len() == 1 && (400..600).contains(&code),
        _ => false,
    }
}

pub(super) fn run(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> io::Result<ExitCode> {
    if args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        write!(out, "{HELP}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let Some(opt) = options(args) else {
        write!(err, "Invalid fixture options.\n{HELP}")?;
        return Ok(ExitCode::from(2));
    };
    let listener = match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, opt.port)) {
        Ok(l) => l,
        Err(e) => {
            writeln!(err, "Could not start local fixture: {e}")?;
            return Ok(ExitCode::FAILURE);
        }
    };
    writeln!(out, "http://{}", listener.local_addr()?)?;
    out.flush()?;
    if opt.tool.is_some() || opt.script.iter().any(|v| v["tool"].is_string()) {
        writeln!(err, "Use a stubbed tool. The application may invoke it.")?;
    }
    let mut nonce = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce)
        .map_err(|_| io::Error::other("Could not generate request IDs"))?;
    let prefix = u128::from_be_bytes(nonce);
    let mut count = 0;
    for conn in listener.incoming() {
        let mut stream = conn?;
        let timeout = Some(Duration::from_secs(10));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        let Ok((path, body)) = request(&mut stream) else {
            let _ = send(&mut stream, 400, false, "{}");
            continue;
        };
        count += 1;
        let step = opt.script.get(count - 1);
        let code = if opt.script.is_empty() {
            opt.fail.unwrap_or(200)
        } else if let Some(v) = step {
            v["fail"]
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .unwrap_or(200)
        } else {
            400
        };
        let sse = code == 200 && body["stream"] == true;
        let result = if code == 200 {
            respond(
                &path,
                &body,
                &opt,
                step,
                sse,
                &format!("{prefix:x}_{count}"),
            )
        } else {
            json!({"type":"error","error":{"type":"api_error","message":"Synthetic failure"}})
                .to_string()
        };
        let _ = send(&mut stream, code, sse, &result);
        writeln!(err, "{count} {path} {code}")?;
        if opt.limit == Some(count) {
            break;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn send(stream: &mut TcpStream, code: u16, sse: bool, body: &str) -> io::Result<()> {
    let mime = if sse {
        "text/event-stream"
    } else {
        "application/json"
    };
    let status = if code == 200 { "OK" } else { "Synthetic error" };
    write!(
        stream,
        "HTTP/1.1 {code} {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn request(stream: &mut TcpStream) -> io::Result<(String, Value)> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let mut reader = BufReader::new(stream);
    let mut headers = (&mut reader).take(32768);
    let mut line = String::new();
    headers.read_line(&mut line)?;
    let mut words = line.split_whitespace();
    if words.next() != Some("POST") {
        return Err(invalid());
    }
    let path = words
        .next()
        .ok_or_else(invalid)?
        .split('?')
        .next()
        .ok_or_else(invalid)?
        .to_owned();
    let path = match path.as_str() {
        "/openai/v1/responses" | "/openai/v1/chat/completions" => path[7..].to_owned(),
        _ => path,
    };
    if !matches!(
        path.as_str(),
        "/v1/responses" | "/v1/chat/completions" | "/v1/messages"
    ) {
        return Err(invalid());
    }
    let mut size = None;
    loop {
        line.clear();
        if headers.read_line(&mut line)? == 0 {
            return Err(invalid());
        }
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.split_once(':').ok_or_else(invalid)?;
        if key.eq_ignore_ascii_case("content-length") {
            if size.is_some() {
                return Err(invalid());
            }
            size = Some(value.trim().parse::<usize>().map_err(|_| invalid())?);
        }
    }
    let mut bytes = vec![
        0;
        size.filter(|n| (1..=4 * 1024 * 1024).contains(n))
            .ok_or_else(invalid)?
    ];
    reader.read_exact(&mut bytes)?;
    let body = serde_json::from_slice::<Value>(&bytes).map_err(|_| invalid())?;
    if !body.is_object() {
        return Err(invalid());
    }
    Ok((path, body))
}

fn needs_tool(body: &Value, name: &str) -> bool {
    if body["tool_choice"] == "none"
        || body["tool_choice"]["type"] == "none"
        || !body["tools"].as_array().is_some_and(|list| {
            list.iter()
                .any(|v| v["name"] == name || v["function"]["name"] == name)
        })
    {
        return false;
    }
    let Some(last) = body["messages"]
        .as_array()
        .or_else(|| body["input"].as_array())
        .and_then(|a| a.last())
    else {
        return true;
    };
    last["role"] != "tool"
        && last["type"] != "function_call_output"
        && !last["content"]
            .as_array()
            .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"))
}

const TEXT: &str = "Local test complete.";
fn respond(
    path: &str,
    body: &Value,
    opt: &Options,
    step: Option<&Value>,
    stream: bool,
    id: &str,
) -> String {
    let model = body["model"]
        .as_str()
        .filter(|s| s.len() <= 200)
        .unwrap_or("fixture");
    let tool = step
        .map_or(opt.tool.as_deref(), |s| s["tool"].as_str())
        .filter(|name| needs_tool(body, name));
    let args = step.and_then(|s| s.get("args")).unwrap_or(&opt.args);
    let reply = step
        .and_then(|s| s["reply"].as_str())
        .or(opt.reply.as_deref())
        .unwrap_or(TEXT);
    match path {
        "/v1/messages" => anthropic(model, tool, args, stream, id, reply),
        "/v1/responses" => responses(model, tool, args, stream, id, reply),
        _ => chat(model, tool, args, stream, id, reply),
    }
}

fn events(list: &[Value], named: bool) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for item in list {
        if named {
            let _ = writeln!(out, "event: {}", item["type"].as_str().unwrap_or_default());
        }
        let _ = writeln!(out, "data: {item}\n");
    }
    if !named {
        out.push_str("data: [DONE]\n\n");
    }
    out
}

fn chat(
    model: &str,
    tool: Option<&str>,
    args: &Value,
    stream: bool,
    id: &str,
    reply: &str,
) -> String {
    let mut msg = json!({"role":"assistant","content":reply});
    let stop = if let Some(name) = tool {
        msg["content"] = Value::Null;
        msg["tool_calls"] = json!([{"id":format!("call_{id}"),"type":"function","function":{"name":name,"arguments":args.to_string()}}]);
        if stream {
            msg["tool_calls"][0]["index"] = json!(0);
        }
        "tool_calls"
    } else {
        "stop"
    };
    let mut response = json!({"id":format!("chatcmpl-{id}"),"object":"chat.completion","model":model,"created":1,
        "usage":{"prompt_tokens":12,"completion_tokens":5,"total_tokens":17},
        "choices":[{"index":0,"finish_reason":stop}]});
    if !stream {
        response["choices"][0]["message"] = msg;
        return response.to_string();
    }
    response["object"] = json!("chat.completion.chunk");
    response["choices"][0]["delta"] = msg;
    events(&[response], false)
}

fn responses(
    model: &str,
    tool: Option<&str>,
    args: &Value,
    stream: bool,
    id: &str,
    reply: &str,
) -> String {
    let item = if let Some(name) = tool {
        json!({"type":"function_call","id":format!("fc_{id}"),"call_id":format!("call_{id}"),"name":name,"arguments":args.to_string(),"status":"completed"})
    } else {
        json!({"type":"message","id":format!("msg_{id}"),"role":"assistant","status":"completed","content":[{"type":"output_text","text":reply,"annotations":[]}]})
    };
    let response = json!({"id":format!("resp_{id}"),"object":"response","model":model,"created_at":1,"status":"completed",
        "output":[item],"usage":{"input_tokens":12,"output_tokens":5,"total_tokens":17,"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}});
    if !stream {
        return response.to_string();
    }
    let mut initial = response.clone();
    initial["status"] = json!("in_progress");
    initial["output"] = json!([]);
    let mut start = item.clone();
    start["status"] = json!("in_progress");
    let mut list = vec![json!({"type":"response.created","response":initial})];
    if tool.is_some() {
        start["arguments"] = json!("");
    } else {
        start["content"] = json!([]);
    }
    list.push(json!({"type":"response.output_item.added","output_index":0,"item":start}));
    if tool.is_some() {
        list.push(json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":format!("fc_{id}"),"delta":args.to_string()}));
        list.push(json!({"type":"response.function_call_arguments.done","output_index":0,"item_id":format!("fc_{id}"),"arguments":args.to_string()}));
    } else {
        list.push(json!({"type":"response.content_part.added","output_index":0,"content_index":0,"item_id":format!("msg_{id}"),"part":{"type":"output_text","text":"","annotations":[]}}));
        list.push(json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":format!("msg_{id}"),"delta":reply}));
        list.push(json!({"type":"response.output_text.done","output_index":0,"content_index":0,"item_id":format!("msg_{id}"),"text":reply}));
        list.push(json!({"type":"response.content_part.done","output_index":0,"content_index":0,"item_id":format!("msg_{id}"),"part":item["content"][0]}));
    }
    list.push(json!({"type":"response.output_item.done","output_index":0,"item":item}));
    list.push(json!({"type":"response.completed","response":response}));
    for (i, event) in list.iter_mut().enumerate() {
        event["sequence_number"] = json!(i);
    }
    events(&list, true)
}

fn anthropic(
    model: &str,
    tool: Option<&str>,
    args: &Value,
    stream: bool,
    id: &str,
    reply: &str,
) -> String {
    let (mut part, delta, reason) = if let Some(name) = tool {
        (
            json!({"type":"tool_use","id":format!("toolu_{id}"),"name":name,"input":args}),
            json!({"type":"input_json_delta","partial_json":args.to_string()}),
            "tool_use",
        )
    } else {
        (
            json!({"type":"text","text":reply}),
            json!({"type":"text_delta","text":reply}),
            "end_turn",
        )
    };
    let mut msg = json!({"id":format!("msg_{id}"),"type":"message","model":model,"role":"assistant","content":[part],
        "stop_reason":reason,"stop_sequence":null,"usage":{"input_tokens":12,"output_tokens":5}});
    if !stream {
        return msg.to_string();
    }
    msg["content"] = json!([]);
    msg["stop_reason"] = Value::Null;
    msg["usage"]["output_tokens"] = json!(0);
    if tool.is_some() {
        part["input"] = json!({});
    } else {
        part["text"] = json!("");
    }
    events(
        &[
            json!({"type":"message_start","message":msg}),
            json!({"type":"content_block_start","index":0,"content_block":part}),
            json!({"type":"content_block_delta","index":0,"delta":delta}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"output_tokens":5}}),
            json!({"type":"message_stop"}),
        ],
        true,
    )
}
