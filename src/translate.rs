// Format translation with OpenAI chat-completions as pivot.
use serde_json::{json, Value};

/// Batas output klien dari semua alias format yang dikenal:
/// OpenAI max_tokens/max_completion_tokens, Responses
/// max_output_tokens, Gemini maxOutputTokens (termasuk bersarang
/// generationConfig), Ollama num_predict (termasuk options), dan
/// Bedrock inferenceConfig.maxTokens. Bila beberapa alias hadir,
/// yang terkecil menang supaya tidak ada batas klien yang dilampaui
/// format tujuan mana pun.
pub fn client_output_limit(body: &Value) -> Option<i64> {
    fn valid(v: Option<&Value>) -> Option<i64> {
        let v = v?;
        let n = v.as_i64()
            .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))?;
        if (1..=1_000_000).contains(&n) { Some(n) } else { None }
    }
    [
        valid(body.get("max_tokens")),
        valid(body.get("max_completion_tokens")),
        valid(body.get("max_output_tokens")),
        valid(body.get("maxOutputTokens")),
        valid(body.get("maxTokens")),
        valid(body.get("num_predict")),
        // Alias lama/provider lain: HF max_new_tokens/max_length,
        // Anthropic lama max_tokens_to_sample. Diperlakukan batas
        // output yang sama, tidak diteruskan mentah ke upstream.
        valid(body.get("max_new_tokens")),
        valid(body.get("max_tokens_to_sample")),
        valid(body.get("max_length")),
        valid(body.pointer("/generationConfig/maxOutputTokens")),
        valid(body.pointer("/generationConfig/max_output_tokens")),
        valid(body.pointer("/generationConfig/maxTokens")),
        valid(body.pointer("/generation_config/maxOutputTokens")),
        valid(body.pointer("/generation_config/max_output_tokens")),
        valid(body.pointer("/options/num_predict")),
        valid(body.pointer("/inferenceConfig/maxTokens")),
        valid(body.pointer("/inferenceConfig/max_tokens")),
        valid(body.pointer("/generationConfig/max_new_tokens")),
        valid(body.pointer("/generationConfig/max_length")),
        valid(body.pointer("/generation_config/max_new_tokens")),
        valid(body.pointer("/parameters/max_new_tokens")),
        valid(body.pointer("/parameters/max_length")),
        valid(body.pointer("/parameters/max_tokens_to_sample")),
    ].into_iter().flatten().min()
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| {
            p.get("text").and_then(|t| t.as_str())
                .or_else(|| p.get("content").and_then(|t| t.as_str()))
        }).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// OpenAI request -> Anthropic Messages request.
pub fn openai_to_anthropic(body: &Value, model: &str) -> Value {
    let mut system = String::new();
    let mut messages = Vec::new();
    if let Some(msgs) = body.get("messages").and_then(|m| m.as_array()) {
        for m in msgs {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let text = text_of(m.get("content").unwrap_or(&Value::Null));
            match role {
                "system" | "developer" => { if !system.is_empty() { system.push('\n'); } system.push_str(&text); }
                "tool" | "function" => messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":m.get("tool_call_id").cloned().unwrap_or(json!("")),"content":text}]})),
                "assistant" => {
                    let mut blocks = Vec::new();
                    if !text.is_empty() { blocks.push(json!({"type":"text","text":text})); }
                    if let Some(calls) = m.get("tool_calls").and_then(|c| c.as_array()) {
                        for c in calls {
                            let args: Value = c.pointer("/function/arguments").and_then(|a| a.as_str())
                                .and_then(|s| serde_json::from_str(s).ok()).unwrap_or(json!({}));
                            blocks.push(json!({"type":"tool_use","id":c.get("id").cloned().unwrap_or(json!("")),"name":c.pointer("/function/name").cloned().unwrap_or(json!("")),"input":args}));
                        }
                    }
                    if blocks.is_empty() { blocks.push(json!({"type":"text","text":""})); }
                    messages.push(json!({"role":"assistant","content":blocks}));
                }
                _ => messages.push(json!({"role":"user","content":text})),
            }
        }
    }
    let mut out = json!({
        "model": model,
        "messages": messages,
        "max_tokens": client_output_limit(body).map(|n| json!(n)).unwrap_or(json!(4096)),
    });
    if !system.is_empty() { out["system"] = json!(system); }
    if let Some(t) = body.get("temperature") { out["temperature"] = t.clone(); }
    match body.get("tool_choice") {
        Some(Value::String(v)) if v == "required" => { out["tool_choice"] = json!({"type":"any"}); }
        Some(Value::String(v)) if v == "none" => { out["tool_choice"] = json!({"type":"none"}); }
        Some(tc) if tc.pointer("/function/name").is_some() => {
            out["tool_choice"] = json!({"type":"tool","name":tc.pointer("/function/name").cloned().unwrap_or(json!(""))});
        }
        _ => {}
    }
    if let Some(tools) = body.get("tools").and_then(|t| t.as_array()) {
        out["tools"] = Value::Array(tools.iter().map(|t| json!({
            "name": t.pointer("/function/name").cloned().unwrap_or(json!("")),
            "description": t.pointer("/function/description").cloned().unwrap_or(json!("")),
            "input_schema": t.pointer("/function/parameters").cloned().unwrap_or(json!({"type":"object","properties":{}})),
        })).collect());
    }
    out
}

/// Anthropic response -> OpenAI response.
pub fn anthropic_to_openai(resp: &Value, model: &str) -> Value {
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    if let Some(blocks) = resp.get("content").and_then(|c| c.as_array()) {
        for b in blocks {
            match b.get("type").and_then(|t| t.as_str()) {
                Some("text") => text.push_str(b.get("text").and_then(|t| t.as_str()).unwrap_or("")),
                Some("tool_use") => tool_calls.push(json!({
                    "id": b.get("id").cloned().unwrap_or(json!("")),
                    "type": "function",
                    "function": {"name": b.get("name").cloned().unwrap_or(json!("")),
                                 "arguments": b.get("input").map(|i| i.to_string()).unwrap_or_else(|| "{}".into())}
                })),
                _ => {}
            }
        }
    }
    let finish = match resp.get("stop_reason").and_then(|s| s.as_str()) {
        Some("tool_use") => "tool_calls",
        Some("max_tokens") => "length",
        _ => "stop",
    };
    let mut message = json!({"role":"assistant","content":text});
    if !tool_calls.is_empty() { message["tool_calls"] = Value::Array(tool_calls); }
    json!({
        "id": resp.get("id").cloned().unwrap_or(json!("chatcmpl-local")),
        "object": "chat.completion", "model": model,
        "choices": [{"index":0,"message":message,"finish_reason":finish}],
        "usage": {
            "prompt_tokens": resp.pointer("/usage/input_tokens").cloned().unwrap_or(json!(0)),
            "completion_tokens": resp.pointer("/usage/output_tokens").cloned().unwrap_or(json!(0)),
        }
    })
}

/// Anthropic request (client-facing /v1/messages) -> OpenAI request.
pub fn anthropic_req_to_openai(body: &Value) -> Value {
    let mut messages = Vec::new();
    if let Some(sys) = body.get("system") {
        let t = text_of(sys);
        if !t.is_empty() { messages.push(json!({"role":"system","content":t})); }
    }
    if let Some(msgs) = body.get("messages").and_then(|m| m.as_array()) {
        for m in msgs {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let content = m.get("content").cloned().unwrap_or(Value::Null);
            let mut tool_calls = Vec::new();
            let mut tool_results: Vec<Value> = Vec::new();
            if let Some(blocks) = content.as_array() {
                for b in blocks {
                    match b.get("type").and_then(|t| t.as_str()) {
                        Some("tool_use") => tool_calls.push(json!({
                            "id": b.get("id").cloned().unwrap_or(json!("")), "type":"function",
                            "function":{"name":b.get("name").cloned().unwrap_or(json!("")),
                                        "arguments":b.get("input").map(|i| i.to_string()).unwrap_or_else(||"{}".into())}})),
                        Some("tool_result") => tool_results.push(json!({
                            "role":"tool","tool_call_id":b.get("tool_use_id").cloned().unwrap_or(json!("")),
                            "content": text_of(b.get("content").unwrap_or(&Value::Null))})),
                        _ => {}
                    }
                }
            }
            let text = text_of(&content);
            if role == "assistant" {
                let mut msg = json!({"role":"assistant","content":text});
                if !tool_calls.is_empty() { msg["tool_calls"] = Value::Array(tool_calls); }
                messages.push(msg);
            } else if !tool_results.is_empty() && text.is_empty() {
                messages.extend(tool_results);
            } else {
                messages.push(json!({"role":"user","content":text}));
                messages.extend(tool_results);
            }
        }
    }
    let mut out = json!({"model": body.get("model").cloned().unwrap_or(json!("")),
                         "messages": messages,
                         "stream": body.get("stream").cloned().unwrap_or(json!(false))});
    out["max_tokens"] = json!(client_output_limit(body).unwrap_or(4096));
    if let Some(v) = body.get("temperature") { out["temperature"] = v.clone(); }
    if let Some(tools) = body.get("tools").and_then(|t| t.as_array()) {
        out["tools"] = Value::Array(tools.iter().map(|t| json!({"type":"function","function":{
            "name": t.get("name").cloned().unwrap_or(json!("")),
            "description": t.get("description").cloned().unwrap_or(json!("")),
            "parameters": t.get("input_schema").cloned().unwrap_or(json!({"type":"object","properties":{}}))}})).collect());
    }
    out
}

/// OpenAI response -> Anthropic response (client-facing /v1/messages).
pub fn openai_resp_to_anthropic(resp: &Value, model: &str) -> Value {
    let msg = resp.pointer("/choices/0/message").cloned().unwrap_or(json!({}));
    let mut blocks = Vec::new();
    let text = msg.get("content").and_then(|c| c.as_str()).unwrap_or("");
    if !text.is_empty() { blocks.push(json!({"type":"text","text":text})); }
    if let Some(calls) = msg.get("tool_calls").and_then(|c| c.as_array()) {
        for c in calls {
            let args: Value = c.pointer("/function/arguments").and_then(|a| a.as_str())
                .and_then(|s| serde_json::from_str(s).ok()).unwrap_or(json!({}));
            blocks.push(json!({"type":"tool_use","id":c.get("id").cloned().unwrap_or(json!("")),
                               "name":c.pointer("/function/name").cloned().unwrap_or(json!("")),"input":args}));
        }
    }
    if blocks.is_empty() { blocks.push(json!({"type":"text","text":""})); }
    let stop = match resp.pointer("/choices/0/finish_reason").and_then(|s| s.as_str()) {
        Some("tool_calls") => "tool_use", Some("length") => "max_tokens", _ => "end_turn",
    };
    json!({"id": resp.get("id").cloned().unwrap_or(json!("msg_local")), "type":"message",
           "role":"assistant","model":model,"content":blocks,"stop_reason":stop,
           "usage":{"input_tokens":resp.pointer("/usage/prompt_tokens").cloned().unwrap_or(json!(0)),
                    "output_tokens":resp.pointer("/usage/completion_tokens").cloned().unwrap_or(json!(0))}})
}

/// OpenAI request -> Gemini generateContent request.
pub fn openai_to_gemini(body: &Value) -> Value {
    let mut system = String::new();
    let mut contents = Vec::new();
    if let Some(msgs) = body.get("messages").and_then(|m| m.as_array()) {
        for m in msgs {
            let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let text = text_of(m.get("content").unwrap_or(&Value::Null));
            match role {
                "system" | "developer" => { if !system.is_empty() { system.push('\n'); } system.push_str(&text); }
                "assistant" => {
                    let mut parts = Vec::new();
                    if !text.is_empty() { parts.push(json!({"text":text})); }
                    if let Some(calls) = m.get("tool_calls").and_then(|c| c.as_array()) {
                        for c in calls {
                            let args: Value = c.pointer("/function/arguments").and_then(|a| a.as_str())
                                .and_then(|a| serde_json::from_str(a).ok()).unwrap_or(json!({}));
                            parts.push(json!({"functionCall":{"name":c.pointer("/function/name").cloned().unwrap_or(json!("")),"args":args}}));
                        }
                    }
                    if parts.is_empty() { parts.push(json!({"text":""})); }
                    contents.push(json!({"role":"model","parts":parts}));
                }
                "tool" | "function" => contents.push(json!({"role":"user","parts":[{"functionResponse":{
                    "name": m.get("name").cloned().unwrap_or(json!("tool")),
                    "response":{"result":text}}}]} )),
                _ => contents.push(json!({"role":"user","parts":[{"text":text}]})),
            }
        }
    }
    let mut out = json!({"contents": contents});
    if !system.is_empty() { out["systemInstruction"] = json!({"parts":[{"text":system}]}); }
    let mut gen = json!({});
    if let Some(v) = body.get("temperature") { gen["temperature"] = v.clone(); }
    gen["maxOutputTokens"] = json!(client_output_limit(body).unwrap_or(4096));
    if let Some(n) = body.get("n").and_then(|v| v.as_i64()).filter(|n| *n > 1) {
        gen["candidateCount"] = json!(n);
    }
    if gen.as_object().map(|o| !o.is_empty()).unwrap_or(false) { out["generationConfig"] = gen; }
    if let Some(tools) = body.get("tools").and_then(|t| t.as_array()) {
        let decls: Vec<Value> = tools.iter().map(|t| json!({
            "name": t.pointer("/function/name").cloned().unwrap_or(json!("")),
            "description": t.pointer("/function/description").cloned().unwrap_or(json!("")),
            "parameters": t.pointer("/function/parameters").cloned().unwrap_or(json!({"type":"object","properties":{}})),
        })).collect();
        if !decls.is_empty() { out["tools"] = json!([{"functionDeclarations": decls}]); }
    }
    out
}

pub fn gemini_to_openai(resp: &Value, model: &str) -> Value {
    // Semua candidates jadi choices (n>1 tidak dibuang diam-diam).
    let candidates = resp.get("candidates").and_then(|c| c.as_array())
        .cloned().unwrap_or_default();
    let mut choices = Vec::new();
    for (ci, cand) in candidates.iter().enumerate() {
        let parts = cand.pointer("/content/parts").and_then(|p| p.as_array())
            .cloned().unwrap_or_default();
        let text: String = parts.iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str())).collect();
        let mut tool_calls = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            if let Some(fc) = part.get("functionCall") {
                tool_calls.push(json!({"id":format!("call_{}_{}", ci, i),"type":"function",
                    "function":{"name":fc.get("name").cloned().unwrap_or(json!("")),
                                "arguments":fc.get("args").map(|a| a.to_string()).unwrap_or_else(|| "{}".into())}}));
            }
        }
        let finish = if tool_calls.is_empty() { "stop" } else { "tool_calls" };
        let mut message = json!({"role":"assistant","content":text});
        if !tool_calls.is_empty() { message["tool_calls"] = Value::Array(tool_calls); }
        choices.push(json!({"index":ci,"message":message,"finish_reason":finish}));
    }
    if choices.is_empty() {
        choices.push(json!({"index":0,
            "message":{"role":"assistant","content":""},"finish_reason":"stop"}));
    }
    json!({"id":"chatcmpl-gemini","object":"chat.completion","model":model,
           "choices":choices,
           "usage":{"prompt_tokens":resp.pointer("/usageMetadata/promptTokenCount").cloned().unwrap_or(json!(0)),
                    "completion_tokens":resp.pointer("/usageMetadata/candidatesTokenCount").cloned().unwrap_or(json!(0))}})
}

/// OpenAI request -> Ollama /api/chat request.
pub fn openai_to_ollama(body: &Value, model: &str) -> Value {
    let messages: Vec<Value> = body.get("messages").and_then(|m| m.as_array()).map(|msgs| {
        msgs.iter().map(|m| json!({
            "role": m.get("role").cloned().unwrap_or(json!("user")),
            "content": text_of(m.get("content").unwrap_or(&Value::Null)),
        })).collect()
    }).unwrap_or_default();
    let mut out = json!({"model": model, "messages": messages, "stream": false});
    let mut options = body.get("options").cloned()
        .filter(|v| v.is_object()).unwrap_or_else(|| json!({}));
    if let Some(v) = body.get("temperature") { options["temperature"] = v.clone(); }
    if let Some(v) = body.get("top_p") { options["top_p"] = v.clone(); }
    options["num_predict"] = json!(client_output_limit(body).unwrap_or(4096));
    if options.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
        out["options"] = options;
    }
    out
}

pub fn ollama_to_openai(resp: &Value, model: &str) -> Value {
    let text = resp.pointer("/message/content").and_then(|c| c.as_str()).unwrap_or("");
    json!({"id":"chatcmpl-ollama","object":"chat.completion","model":model,
           "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],
           "usage":{"prompt_tokens":resp.get("prompt_eval_count").cloned().unwrap_or(json!(0)),
                    "completion_tokens":resp.get("eval_count").cloned().unwrap_or(json!(0))}})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn anthropic_roundtrip_text_and_tool() {
        let body = json!({"messages":[
            {"role":"system","content":"be terse"},
            {"role":"user","content":"hi"},
            {"role":"assistant","content":"","tool_calls":[{"id":"c1","type":"function","function":{"name":"ls","arguments":"{\"path\":\".\"}"}}]},
            {"role":"tool","tool_call_id":"c1","content":"a.rs"}]});
        let a = openai_to_anthropic(&body, "claude-x");
        assert_eq!(a["system"], "be terse");
        assert_eq!(a["messages"][1]["content"][0]["type"], "tool_use");
        assert_eq!(a["messages"][2]["content"][0]["type"], "tool_result");
        let resp = json!({"id":"msg_1","content":[{"type":"text","text":"done"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}});
        let o = anthropic_to_openai(&resp, "claude-x");
        assert_eq!(o["choices"][0]["message"]["content"], "done");
        assert_eq!(o["usage"]["prompt_tokens"], 3);
    }
    #[test]
    fn gemini_and_ollama() {
        let body = json!({"messages":[{"role":"system","content":"s"},{"role":"user","content":"q"}]});
        let g = openai_to_gemini(&body);
        assert_eq!(g["contents"][0]["role"], "user");
        assert!(g.get("systemInstruction").is_some());
        let o = openai_to_ollama(&body, "llama3");
        assert_eq!(o["messages"][1]["content"], "q");
    }
    #[test]
    fn client_anthropic_to_openai() {
        let body = json!({"model":"x/y","system":"sys","messages":[{"role":"user","content":"hi"}],"max_tokens":10});
        let o = anthropic_req_to_openai(&body);
        assert_eq!(o["messages"][0]["role"], "system");
        assert_eq!(o["messages"][1]["content"], "hi");
    }
}

// ---------- OpenAI Responses API <-> Chat Completions ----------

fn responses_content_to_chat(content: &Value) -> Value {
    match content {
        Value::String(s) => json!(s),
        Value::Array(parts) => {
            let mut out = Vec::new();
            for part in parts {
                match part.get("type").and_then(|t| t.as_str()) {
                    Some("input_text") | Some("output_text") | Some("text") => {
                        out.push(json!({"type":"text","text":part.get("text").cloned().unwrap_or(json!(""))}));
                    }
                    Some("input_image") => {
                        let url = part.get("image_url").cloned().unwrap_or(json!(""));
                        out.push(json!({"type":"image_url","image_url":{"url":url}}));
                    }
                    _ => {
                        if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                            out.push(json!({"type":"text","text":t}));
                        }
                    }
                }
            }
            if out.len() == 1 && out[0].get("type").and_then(|t| t.as_str()) == Some("text") {
                out[0]["text"].clone()
            } else { Value::Array(out) }
        }
        _ => json!(""),
    }
}

/// Responses request -> Chat Completions request.
pub fn responses_to_chat(body: &Value) -> Value {
    let mut messages = Vec::new();
    if let Some(inst) = body.get("instructions").and_then(|i| i.as_str()) {
        if !inst.is_empty() { messages.push(json!({"role":"system","content":inst})); }
    }
    match body.get("input") {
        Some(Value::String(s)) => messages.push(json!({"role":"user","content":s})),
        Some(Value::Array(items)) => {
            for item in items {
                match item.get("type").and_then(|t| t.as_str()) {
                    Some("function_call") => messages.push(json!({
                        "role":"assistant","content":Value::Null,
                        "tool_calls":[{"id":item.get("call_id").cloned().unwrap_or(json!("call_1")),
                            "type":"function",
                            "function":{"name":item.get("name").cloned().unwrap_or(json!("")),
                                "arguments":item.get("arguments").cloned().unwrap_or(json!("{}"))}}]})),
                    Some("function_call_output") => messages.push(json!({
                        "role":"tool",
                        "tool_call_id":item.get("call_id").cloned().unwrap_or(json!("call_1")),
                        "content":item.get("output").cloned().unwrap_or(json!(""))})),
                    Some("reasoning") => {}
                    _ => {
                        let role = item.get("role").and_then(|r| r.as_str()).unwrap_or("user");
                        let role = if role == "developer" { "system" } else { role };
                        let content = item.get("content").cloned().unwrap_or(json!(""));
                        messages.push(json!({"role":role,"content":responses_content_to_chat(&content)}));
                    }
                }
            }
        }
        _ => {}
    }
    if messages.is_empty() { messages.push(json!({"role":"user","content":""})); }
    let mut out = json!({"model": body.get("model").cloned().unwrap_or(json!("")),
                         "messages": messages, "stream": false});
    out["max_tokens"] = json!(client_output_limit(body).unwrap_or(4096));
    if let Some(v) = body.get("temperature") { out["temperature"] = v.clone(); }
    if let Some(v) = body.get("top_p") { out["top_p"] = v.clone(); }
    if let Some(tools) = body.get("tools").and_then(|t| t.as_array()) {
        let mapped: Vec<Value> = tools.iter().filter(|t| {
            t.get("type").and_then(|x| x.as_str()) == Some("function")
        }).map(|t| {
            // Responses tools flat {name,parameters}; sebagian klien mengirim nested.
            if t.get("function").is_some() { t.clone() } else {
                json!({"type":"function","function":{
                    "name":t.get("name").cloned().unwrap_or(json!("")),
                    "description":t.get("description").cloned().unwrap_or(json!("")),
                    "parameters":t.get("parameters").cloned().unwrap_or(json!({"type":"object","properties":{}}))}})
            }
        }).collect();
        if !mapped.is_empty() { out["tools"] = Value::Array(mapped); }
    }
    match body.get("tool_choice") {
        Some(Value::String(s)) => { out["tool_choice"] = json!(s); }
        Some(tc) if tc.get("type").and_then(|t| t.as_str()) == Some("function") => {
            let name = tc.get("name").cloned()
                .or_else(|| tc.pointer("/function/name").cloned()).unwrap_or(json!(""));
            out["tool_choice"] = json!({"type":"function","function":{"name":name}});
        }
        _ => {}
    }
    if let Some(effort) = body.pointer("/reasoning/effort") {
        out["reasoning_effort"] = effort.clone();
    }
    out
}

/// Chat Completions response -> Responses response object.
pub fn chat_to_responses(completion: &Value, model: &str, resp_id: &str, created_at: i64) -> Value {
    let msg = completion.pointer("/choices/0/message").cloned().unwrap_or(json!({}));
    let text = msg.get("content").and_then(|c| c.as_str()).unwrap_or("");
    let mut output = Vec::new();
    if !text.is_empty() {
        output.push(json!({"type":"message","id":format!("msg_{}", &resp_id[5.min(resp_id.len())..]),
            "status":"completed","role":"assistant",
            "content":[{"type":"output_text","text":text,"annotations":[]}]}));
    }
    if let Some(calls) = msg.get("tool_calls").and_then(|c| c.as_array()) {
        for (i, c) in calls.iter().enumerate() {
            output.push(json!({"type":"function_call",
                "id":format!("fc_{}_{}", &resp_id[5.min(resp_id.len())..], i),
                "call_id":c.get("id").cloned().unwrap_or(json!(format!("call_{}", i))),
                "name":c.pointer("/function/name").cloned().unwrap_or(json!("")),
                "arguments":c.pointer("/function/arguments").cloned().unwrap_or(json!("{}")),
                "status":"completed"}));
        }
    }
    if output.is_empty() {
        output.push(json!({"type":"message","id":format!("msg_{}", &resp_id[5.min(resp_id.len())..]),
            "status":"completed","role":"assistant",
            "content":[{"type":"output_text","text":"","annotations":[]}]}));
    }
    let tin = completion.pointer("/usage/prompt_tokens").cloned().unwrap_or(json!(0));
    let tout = completion.pointer("/usage/completion_tokens").cloned().unwrap_or(json!(0));
    let total = tin.as_i64().unwrap_or(0) + tout.as_i64().unwrap_or(0);
    json!({"id":resp_id,"object":"response","created_at":created_at,"status":"completed",
        "error":Value::Null,"incomplete_details":Value::Null,
        "model":model,"output":output,"output_text":text,
        "parallel_tool_calls":true,"tool_choice":"auto","tools":[],
        "usage":{"input_tokens":tin,"input_tokens_details":{"cached_tokens":0},
                 "output_tokens":tout,"output_tokens_details":{"reasoning_tokens":0},
                 "total_tokens":total}})
}
