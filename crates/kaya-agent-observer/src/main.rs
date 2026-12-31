//! Hook 必须不影响原生 CLI：所有失败静默 exit(0)，不输出审批或建议。
use kaya_agent_observer::{
    adapters,
    transport::{HELPER_DEADLINE, MAX_STDIN_BYTES},
};
use std::io::Read;

fn main() {
    std::panic::set_hook(Box::new(|_| {}));
    // stdin、connect、解析、ACK 合用绝对上限；不是每步重新获得 250ms。
    // 独立 helper 无清理承诺、无持久写；watchdog 只终止本进程。
    if std::thread::Builder::new()
        .spawn(|| {
            std::thread::sleep(HELPER_DEADLINE);
            std::process::exit(0);
        })
        .is_err()
    {
        return;
    }
    let _ = forward();
}

fn forward() -> Option<()> {
    let mut args = std::env::args().skip(1);
    let mut fixed = std::collections::HashMap::new();
    while let Some(key) = args.next() {
        // 固定六参数；未知或重复参数静默拒绝，不建立连接。
        if ![
            "--agent",
            "--adapter-schema",
            "--installation",
            "--revision",
            "--endpoint",
            "--event",
        ]
        .contains(&key.as_str())
            || fixed.contains_key(&key)
        {
            return None;
        }
        let value = args.next()?;
        if value.len() > 4096 {
            return None;
        }
        fixed.insert(key, value);
    }
    if fixed.len() != 6 {
        return None;
    }
    // 协议号是安装时固定的；不再读取或比较 Agent 版本。
    let adapter_schema: u32 = fixed.get("--adapter-schema")?.parse().ok()?;
    if adapter_schema != adapters::ADAPTER_SCHEMA_V2 {
        return None;
    }
    let mut raw = Vec::new();
    std::io::stdin()
        .take((MAX_STDIN_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() > MAX_STDIN_BYTES {
        return None;
    }
    let mut payload: serde_json::Value = serde_json::from_slice(&raw).ok()?;
    let agent = fixed.get("--agent")?.clone();
    let event_name = fixed.get("--event")?.clone();
    let normalized = if agent != "opencode" {
        // Hook 名来自安装器固定参数，payload 不能改成另外一种能力。
        if let Some(object) = payload.as_object_mut() {
            object.insert(
                "hook_event_name".into(),
                serde_json::Value::String(event_name.clone()),
            );
        }
        adapters::normalize(&agent, adapter_schema, &payload).ok()
    } else if payload.get("type").and_then(serde_json::Value::as_str) == Some(event_name.as_str()) {
        adapters::normalize(&agent, adapter_schema, &payload).ok()
    } else {
        // payload 试图改写事件名：只形成固定拒绝计数，不放行任何正文。
        None
    };
    #[cfg(unix)]
    {
        use kaya_agent_observer::transport::{
            connect_verified, WireMessage, WireRejection, WIRE_SCHEMA_VERSION,
        };
        let mut client = connect_verified(std::path::Path::new(fixed.get("--endpoint")?)).ok()?;
        let (event, rejection) = match normalized {
            Some(event) => (Some(serde_json::to_value(event).ok()?), None),
            None => (None, Some(WireRejection::NormalizeRejected)),
        };
        let wire = WireMessage {
            schema_version: WIRE_SCHEMA_VERSION,
            collector_epoch: client.descriptor.collector_epoch.clone(),
            installation_id: fixed.get("--installation")?.clone(),
            consent_revision: fixed.get("--revision")?.parse().ok()?,
            agent_id: agent,
            adapter_schema,
            contract_revision: adapters::EVENT_CONTRACT_REVISION,
            event,
            rejection,
        };
        client.send(&wire).ok()?;
        // 连接保持存活直到 Collector 完成原生身份采样并把固定候选放入队列。
        client.receive_ack().ok()?;
    }
    #[cfg(not(unix))]
    {
        let _ = normalized; /* Named Pipe 未完成实机验收，明确 unsupported。 */
    }
    Some(())
}
