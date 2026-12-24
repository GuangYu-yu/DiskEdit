//! 载体串口协议：一行一个 JSON 帧，握手、请求、结果与关闭。
//!
//! 解析是严格的：每帧必须带 `v` 与已知 `type`；结果帧必须同时带结论与几何，
//! 缺项按协议错误结束，不按缺省值补成某一类。

use std::io::{BufRead, ErrorKind, Read, Write};
use std::os::fd::RawFd;
use std::path::Path;
use std::time::{Duration, Instant};

use diskedit_core::fs::FsKind;
use diskedit_core::text::escape_single_line;
use diskedit_core::write::{DiskLength, WriteRequest, validate_batch};
use serde_json::{Value, json};

use crate::platform::{OnlineReport, PlatformError, PlatformResult};

/// 协议版本。
pub const VERSION: u64 = 1;
/// 一行帧的上限。
pub const MAX_FRAME: usize = 1 << 20;
/// 错误文案里保留的 guest 文本长度上限；超出部分截断，避免把大帧复制进日志。
const MAX_LOG_FIELD: usize = 2048;

/// 宿主与 QEMU 之间的协议管道（子进程的 stdin/stdout），不是来宾磁盘。
///
/// 这条通道上的读写失败与目标设备无关，归因时用它当路径，避免把管道故障写成
/// 某个磁盘的 I/O 错误。
pub(super) const CHANNEL: &str = "<qemu protocol channel>";

/// 把来宾提供的文本净化成单行可打印片段，避免控制、格式、换行字符和超长内容
/// 进入宿主日志、终端或记录文案。转义规则来自 core，本层只按已转义字节数限长。
pub fn sanitize_for_log(text: &str) -> String {
    let mut out = String::new();
    let mut truncated = false;
    for ch in text.chars() {
        if out.len() >= MAX_LOG_FIELD {
            truncated = true;
            break;
        }
        let mut utf8 = [0_u8; 4];
        out.push_str(&escape_single_line(ch.encode_utf8(&mut utf8)));
    }
    if truncated {
        out.push_str("... (truncated)");
    }
    out
}

fn encode_frame(frame: &Value) -> std::io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(frame)
        .map_err(|error| std::io::Error::new(ErrorKind::InvalidData, error.to_string()))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_FRAME {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "a carrier frame exceeds the size limit",
        ));
    }
    Ok(bytes)
}

/// 写出一帧并立即刷新；超过 [`MAX_FRAME`] 的帧在写任何字节之前拒绝。
pub fn emit(out: &mut impl Write, frame: &Value) -> std::io::Result<()> {
    let bytes = encode_frame(frame)?;
    out.write_all(&bytes)?;
    out.flush()
}

/// 有界行读取：只接受以换行结束、以 `{` 开头且版本相符的完整帧。
///
/// 读取本身就按 [`MAX_FRAME`] 截断：对端一直不换行时，缓冲最多增长到上限
/// 再多一个字节，随后按超限拒绝，而不是先把整条流读进内存再判断。流在换行
/// 之前结束按截断帧拒绝，不把半帧当作完整消息。
pub fn read_frame(reader: &mut impl BufRead) -> PlatformResult<Value> {
    let mut line = Vec::new();
    let mut limited = reader.take(MAX_FRAME as u64 + 1);
    let read = limited
        .read_until(b'\n', &mut line)
        .map_err(|error| PlatformError::parse(format!("cannot read a carrier frame: {error}")))?;
    if read == 0 {
        return Err(PlatformError::parse("the carrier closed its output"));
    }
    if line.len() > MAX_FRAME {
        return Err(PlatformError::parse(
            "a carrier frame exceeds the size limit",
        ));
    }
    parse_frame(line)
}

/// 有界帧读取：与 [`read_frame`] 共用同一套解析，但整次等待受 `timeout` 约束。
///
/// `fd` 必须是 `reader` 底层的同一个描述符且已置为非阻塞；缓冲为空时
/// `fill_buf` 返回 `WouldBlock`，这里用 `poll` 等到截止时间再重试。
pub fn read_frame_within(
    reader: &mut impl BufRead,
    fd: RawFd,
    timeout: Duration,
) -> PlatformResult<Value> {
    let deadline = Instant::now() + timeout;
    read_frame_until_with(reader, fd, deadline, Some(timeout))
}

/// 在绝对截止时间前读一帧；调用方持有的总 deadline 不会因单帧到达而重置。
pub fn read_frame_until(
    reader: &mut impl BufRead,
    fd: RawFd,
    deadline: Instant,
) -> PlatformResult<Value> {
    read_frame_until_with(reader, fd, deadline, None)
}

fn read_frame_until_with(
    reader: &mut impl BufRead,
    fd: RawFd,
    deadline: Instant,
    timeout: Option<Duration>,
) -> PlatformResult<Value> {
    let mut line = Vec::new();
    loop {
        match reader.fill_buf() {
            Ok([]) => {
                if line.is_empty() {
                    return Err(PlatformError::io(
                        Path::new(CHANNEL),
                        std::io::Error::new(
                            ErrorKind::UnexpectedEof,
                            "the carrier closed its output",
                        ),
                    ));
                }
                return Err(PlatformError::parse(
                    "a carrier frame is truncated: the stream ended before a newline",
                ));
            }
            Ok(buffer) => {
                let used = buffer
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map_or(buffer.len(), |at| at + 1);
                line.extend_from_slice(&buffer[..used]);
                reader.consume(used);
                if line.len() > MAX_FRAME {
                    return Err(PlatformError::parse(
                        "a carrier frame exceeds the size limit",
                    ));
                }
                if line.last() == Some(&b'\n') {
                    break;
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                wait_for(fd, libc::POLLIN, deadline).map_err(|error| wait_error(error, timeout))?;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(PlatformError::io(Path::new(CHANNEL), error));
            }
        }
    }
    parse_frame(line)
}

/// 有界帧写出：序列化结果与 [`emit`] 相同，只把等待可写的时间限制在 `timeout` 内。
pub fn emit_within(
    out: &mut impl Write,
    fd: RawFd,
    frame: &Value,
    timeout: Duration,
) -> std::io::Result<()> {
    let bytes = encode_frame(frame)?;
    write_all_within(out, fd, &bytes, timeout).map_err(|error| {
        if error.kind() == ErrorKind::TimedOut {
            std::io::Error::new(
                ErrorKind::TimedOut,
                format!(
                    "timed out writing a carrier frame after {} ms",
                    timeout.as_millis()
                ),
            )
        } else {
            error
        }
    })
}

fn parse_frame(line: Vec<u8>) -> PlatformResult<Value> {
    if line.last() != Some(&b'\n') {
        return Err(PlatformError::parse(
            "a carrier frame is truncated: no trailing newline",
        ));
    }
    let mut content = &line[..line.len() - 1];
    // 串口 tty 的 ONLCR 会把来宾写出的 `\n` 变成 `\r\n`；只剥掉行尾这一个
    // 终止符 `\r`，内容中任何其它 `\r`/`\n` 仍按嵌入换行拒绝。
    if content.last() == Some(&b'\r') {
        content = &content[..content.len() - 1];
    }
    let text = String::from_utf8(content.to_vec())
        .map_err(|_| PlatformError::parse("a carrier frame is not valid UTF-8"))?;
    if text.contains(['\n', '\r']) {
        return Err(PlatformError::parse(
            "a carrier frame contains an embedded line break",
        ));
    }
    if !text.starts_with('{') {
        return Err(PlatformError::parse(format!(
            "the carrier sent a non-frame line: {}",
            sanitize_for_log(&text)
        )));
    }
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| PlatformError::parse(format!("a carrier frame is not JSON: {error}")))?;
    if value.get("v").and_then(Value::as_u64) != Some(VERSION) {
        return Err(PlatformError::parse(
            "a carrier frame declares an unsupported protocol version",
        ));
    }
    if value
        .get("type")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(PlatformError::parse("a carrier frame has no type"));
    }
    Ok(value)
}

/// 把写入限制在截止时间内完成；管道满时等待可写，而不是永久阻塞。
fn write_all_within(
    out: &mut impl Write,
    fd: RawFd,
    mut bytes: &[u8],
    timeout: Duration,
) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    while !bytes.is_empty() {
        match out.write(bytes) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "the carrier accepted no bytes",
                ));
            }
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                wait_for(fd, libc::POLLOUT, deadline)?;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    out.flush()
}

/// 等到 `fd` 上出现 `events` 或截止时间到达；被信号打断时按剩余时间重试。
fn wait_for(fd: RawFd, events: libc::c_short, deadline: Instant) -> std::io::Result<()> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(ErrorKind::TimedOut, "deadline reached"));
        }
        let millis = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut ready = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: pollfd 位于栈上且 nfds 为 1，poll 只写回 revents。
        let count = unsafe { libc::poll(&mut ready, 1, millis) };
        match count {
            0 => return Err(std::io::Error::new(ErrorKind::TimedOut, "deadline reached")),
            -1 => {
                let error = std::io::Error::last_os_error();
                if error.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            _ => {
                if ready.revents & libc::POLLNVAL != 0 {
                    return Err(std::io::Error::new(
                        ErrorKind::InvalidInput,
                        "the carrier descriptor is not open",
                    ));
                }
                return Ok(());
            }
        }
    }
}

/// 读等待失败：把超时化成明确文案的 I/O 失败，不伪造成协议解析错。
fn wait_error(error: std::io::Error, timeout: Option<Duration>) -> PlatformError {
    if error.kind() == ErrorKind::TimedOut {
        let message = match timeout {
            Some(timeout) => format!("no carrier frame within {} ms", timeout.as_millis()),
            None => "no carrier frame before the session deadline".to_owned(),
        };
        PlatformError::io(
            Path::new(CHANNEL),
            std::io::Error::new(ErrorKind::TimedOut, message),
        )
    } else {
        PlatformError::io(Path::new(CHANNEL), error)
    }
}

pub fn boot() -> Value {
    json!({ "v": VERSION, "type": "boot" })
}

pub fn hello(token: &str, binary_version: &str, disk_size: u64, sector_size: u64) -> Value {
    json!({
        "v": VERSION,
        "type": "hello",
        "token": token,
        "binary_version": binary_version,
        "disk_size": disk_size,
        "sector_size": sector_size,
    })
}

pub fn ready(
    binary_version: &str,
    disk_size: u64,
    sector_size: u64,
    sid: &str,
    worker_sha256: &[u8; 32],
) -> Value {
    json!({
        "v": VERSION,
        "type": "ready",
        "binary_version": binary_version,
        "disk_size": disk_size,
        "sector_size": sector_size,
        "sid": sid,
        "worker_sha256": hex_encode(worker_sha256),
    })
}

pub fn online_grow(id: u64, sid: &str, partition: u32, filesystem: FsKind, bytes: u64) -> Value {
    json!({
        "v": VERSION,
        "type": "online_grow",
        "id": id,
        "sid": sid,
        "partition": partition,
        "filesystem": filesystem.as_str(),
        "bytes": bytes,
    })
}

/// 整盘离线写入帧：每段是绝对偏移与十六进制字节。
pub fn write_disk(id: u64, sid: &str, writes: &[WriteRequest]) -> Value {
    let chunks: Vec<Value> = writes
        .iter()
        .map(|write| json!({ "offset": write.offset(), "bytes": hex_encode(write.bytes()) }))
        .collect();
    json!({
        "v": VERSION,
        "type": "write_disk",
        "id": id,
        "sid": sid,
        "writes": chunks,
    })
}

pub fn decode_write_disk(
    frame: &Value,
    sid: &str,
    disk_size: u64,
) -> PlatformResult<(u64, Vec<WriteRequest>)> {
    if frame.get("sid").and_then(Value::as_str) != Some(sid) {
        return Err(PlatformError::parse("a request carries a wrong session id"));
    }
    let id = frame
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| PlatformError::parse("a request has no id"))?;
    let chunks = frame
        .get("writes")
        .and_then(Value::as_array)
        .ok_or_else(|| PlatformError::parse("a write request has no segments"))?;
    let mut writes = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let offset = chunk
            .get("offset")
            .and_then(Value::as_u64)
            .ok_or_else(|| PlatformError::parse("a write segment has no offset"))?;
        let text = chunk
            .get("bytes")
            .and_then(Value::as_str)
            .ok_or_else(|| PlatformError::parse("a write segment has no bytes"))?;
        let bytes = hex_decode(text)
            .ok_or_else(|| PlatformError::parse("a write segment is not hexadecimal"))?;
        let request = WriteRequest::new(offset, bytes)
            .map_err(|error| PlatformError::parse(error.to_string()))?;
        writes.push(request);
    }
    if writes.is_empty() {
        return Err(PlatformError::parse("a write request has no bytes"));
    }
    validate_batch(&writes, DiskLength::Known(disk_size), None)
        .map_err(|error| PlatformError::parse(error.to_string()))?;
    Ok((id, writes))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(b"0123456789abcdef"[(byte >> 4) as usize]));
        out.push(char::from(b"0123456789abcdef"[(byte & 0x0f) as usize]));
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks(2) {
        let hi = digit(pair[0])?;
        let lo = digit(pair[1])?;
        out.push(hi << 4 | lo);
    }
    Some(out)
}

fn digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 来宾对一次请求的结论。
#[derive(Debug)]
pub enum Reply {
    /// 操作完成；几何是可选的回读事实。
    Applied(OnlineReport),
    /// 操作失败；成因照原文带回。
    Failed(String),
}

pub fn result(id: u64, sid: &str, reply: &Reply) -> Value {
    match reply {
        Reply::Applied(report) => json!({
            "v": VERSION,
            "type": "result",
            "id": id,
            "sid": sid,
            "outcome": "applied",
            "blocks": report.blocks,
            "block_size": report.block_size,
            "cause": Value::Null,
        }),
        Reply::Failed(cause) => json!({
            "v": VERSION,
            "type": "result",
            "id": id,
            "sid": sid,
            "outcome": "failed",
            "blocks": Value::Null,
            "block_size": Value::Null,
            "cause": cause,
        }),
    }
}

pub fn shutdown(sid: &str) -> Value {
    json!({ "v": VERSION, "type": "shutdown", "sid": sid })
}

pub fn bye(sid: &str) -> Value {
    json!({ "v": VERSION, "type": "bye", "sid": sid })
}

/// 解出来宾的结果帧；结论、会话号与几何逐项核对。
pub fn decode_result(frame: &Value, id: u64, sid: &str) -> PlatformResult<Reply> {
    if frame.get("id").and_then(Value::as_u64) != Some(id) {
        return Err(PlatformError::parse(
            "the carrier result belongs to another request",
        ));
    }
    if frame.get("sid").and_then(Value::as_str) != Some(sid) {
        return Err(PlatformError::parse(
            "the carrier result has a wrong session id",
        ));
    }
    match frame.get("outcome").and_then(Value::as_str) {
        Some("applied") => {
            // 两个几何字段必须出现；值可以是 null（该家族没有几何回读），但缺键、
            // 非整数或负数意味着回执不是本协议写出的，按协议错误拒绝而不是补默认值。
            let blocks = geometry_field(frame, "blocks")?;
            let block_size = geometry_field(frame, "block_size")?;
            Ok(Reply::Applied(OnlineReport { blocks, block_size }))
        }
        Some("failed") => {
            let cause = frame
                .get("cause")
                .and_then(Value::as_str)
                .ok_or_else(|| PlatformError::parse("a failed carrier result has no cause"))?;
            Ok(Reply::Failed(sanitize_for_log(cause)))
        }
        _ => Err(PlatformError::parse(
            "the carrier result declares no known outcome",
        )),
    }
}

fn geometry_field(frame: &Value, name: &str) -> PlatformResult<Option<u64>> {
    let value = frame.get(name).ok_or_else(|| {
        PlatformError::parse(format!("an applied carrier result has no {name} field"))
    })?;
    match value {
        Value::Null => Ok(None),
        Value::Number(number) => number.as_u64().map(Some).ok_or_else(|| {
            PlatformError::parse(format!(
                "an applied carrier result has a non-unsigned {name} field"
            ))
        }),
        Value::Bool(_) | Value::String(_) | Value::Array(_) | Value::Object(_) => {
            Err(PlatformError::parse(format!(
                "an applied carrier result has a non-numeric {name} field"
            )))
        }
    }
}

/// 请求帧的字段。
pub struct GrowRequest {
    pub id: u64,
    pub partition: u32,
    pub filesystem: FsKind,
    pub bytes: u64,
}

pub fn decode_request(frame: &Value, sid: &str) -> PlatformResult<GrowRequest> {
    if frame.get("sid").and_then(Value::as_str) != Some(sid) {
        return Err(PlatformError::parse("a request carries a wrong session id"));
    }
    let id = frame
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| PlatformError::parse("a request has no id"))?;
    let partition = frame
        .get("partition")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| PlatformError::parse("a request has no partition number"))?;
    let filesystem = frame
        .get("filesystem")
        .and_then(Value::as_str)
        .and_then(FsKind::from_name)
        .ok_or_else(|| PlatformError::parse("a request names no known filesystem"))?;
    let bytes = frame
        .get("bytes")
        .and_then(Value::as_u64)
        .ok_or_else(|| PlatformError::parse("a request has no target size"))?;
    Ok(GrowRequest {
        id,
        partition,
        filesystem,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_without_a_trailing_newline_is_refused_as_truncated() {
        let mut stream = std::io::Cursor::new(br#"{"v":1,"type":"ready"}"#.to_vec());
        let error = read_frame(&mut stream).expect_err("缺少换行的帧必须按截断拒绝");
        assert!(
            error.to_string().contains("newline") || error.to_string().contains("truncated"),
            "{error}"
        );
    }

    #[test]
    fn a_stream_that_ends_before_the_newline_is_a_protocol_error() {
        let mut stream = std::io::Cursor::new(br#"{"v":1,"type":"ready"}"#.to_vec());
        let error = read_frame_within(&mut stream, 0, Duration::from_millis(10))
            .expect_err("EOF 前缺少换行的半帧必须拒绝");
        assert!(
            error.to_string().contains("newline") || error.to_string().contains("truncated"),
            "{error}"
        );
    }

    #[test]
    fn emitting_a_frame_over_the_limit_is_refused_without_writing() {
        let frame = json!({
            "v": VERSION,
            "type": "noise",
            "pad": "x".repeat(MAX_FRAME),
        });
        let mut out = Vec::new();
        let error = emit(&mut out, &frame).expect_err("超限帧不得写出");
        assert!(error.to_string().contains("size limit"), "{error}");
        assert!(out.is_empty(), "超限帧不得写入任何字节");
    }

    #[test]
    fn emitting_an_over_limit_frame_within_a_deadline_writes_nothing() {
        let frame = json!({
            "v": VERSION,
            "type": "noise",
            "pad": "x".repeat(MAX_FRAME),
        });
        let mut out = Vec::new();
        let error = emit_within(&mut out, 0, &frame, Duration::from_millis(10))
            .expect_err("超限帧不得写出");
        assert!(error.to_string().contains("size limit"), "{error}");
        assert!(out.is_empty(), "超限帧不得写入任何字节");
    }

    #[test]
    fn a_wrong_type_geometry_field_is_a_protocol_error() {
        let mut frame = result(
            3,
            "sid",
            &Reply::Applied(OnlineReport {
                blocks: Some(65536),
                block_size: Some(1024),
            }),
        );
        frame["blocks"] = json!("65536");
        assert!(
            decode_result(&frame, 3, "sid").is_err(),
            "非 null 非整数几何字段必须按协议错误拒绝"
        );
        frame["blocks"] = Value::Null;
        frame["block_size"] = json!(1024);
        assert!(
            decode_result(&frame, 3, "sid").is_ok(),
            "单侧 null 由上层拒绝"
        );
    }

    #[test]
    fn a_tty_crlf_terminator_is_accepted_but_an_embedded_cr_is_rejected() {
        let mut stream = std::io::Cursor::new(b"{\"v\":1,\"type\":\"ready\"}\r\n".to_vec());
        let frame = read_frame(&mut stream).expect("串口 ONLCR 产生的 CRLF 行尾应接受");
        assert_eq!(frame["type"], "ready");

        let mut stream = std::io::Cursor::new(b"{\"v\":1,\"type\":\"ready\"\r}\n".to_vec());
        let error = read_frame(&mut stream).expect_err("内容中的裸 CR 必须拒绝");
        assert!(error.to_string().contains("embedded line break"), "{error}");
    }

    #[test]
    fn a_non_frame_line_does_not_inject_control_characters_into_errors() {
        let mut stream = std::io::Cursor::new(b"\x1b[2Jforged\n".to_vec());
        let error = read_frame(&mut stream).expect_err("非帧行必须拒绝");
        let text = error.to_string();
        assert!(
            !text.contains('\x1b'),
            "错误文案包含未净化的控制字符: {text:?}"
        );
        assert!(!text.contains('\n'), "错误文案包含原始换行: {text:?}");
    }

    #[test]
    fn a_guest_m_supplied_cause_is_sanitized_before_host_output() {
        let frame = result(
            1,
            "sid",
            &Reply::Failed("boom\nforged line\x1b[31m".to_owned()),
        );
        let reply = decode_result(&frame, 1, "sid").expect("failed 帧应可解");
        let Reply::Failed(cause) = reply else {
            panic!("应解成 Failed");
        };
        assert!(!cause.contains('\n'), "guest 原因不得含换行: {cause:?}");
        assert!(
            !cause.contains('\x1b'),
            "guest 原因不得含控制字符: {cause:?}"
        );
        assert!(
            cause.contains("boom") && cause.contains("forged line"),
            "{cause:?}"
        );
    }

    #[test]
    fn a_frame_without_a_newline_is_read_up_to_the_limit_only() {
        // 对端一直不换行：读取必须在 MAX_FRAME + 1 字节处停下，剩下的一次都没读。
        let mut stream = std::io::Cursor::new(vec![b'x'; MAX_FRAME * 3]);
        let error = read_frame(&mut stream).expect_err("超限帧必须拒绝");
        assert!(error.to_string().contains("size limit"), "{error}");
        assert_eq!(
            stream.position(),
            MAX_FRAME as u64 + 1,
            "读取必须在上限处截断，而不是把整条流读进内存"
        );
    }

    #[test]
    fn an_over_long_frame_that_ends_with_a_newline_is_still_refused() {
        // 行最终会有换行，但整行超过上限：读取停在上限 + 1 字节并按超限拒绝。
        let mut bytes = vec![b'{'; MAX_FRAME + 100];
        bytes.push(b'\n');
        let mut stream = std::io::Cursor::new(bytes);
        let error = read_frame(&mut stream).expect_err("超限帧必须拒绝");
        assert!(error.to_string().contains("size limit"), "{error}");
        assert_eq!(stream.position(), MAX_FRAME as u64 + 1);
    }

    #[test]
    fn a_closed_protocol_pipe_is_a_channel_io_error() {
        let mut closed = std::io::Cursor::new(Vec::<u8>::new());
        let error = read_frame_within(&mut closed, 0, Duration::from_millis(10))
            .expect_err("空流必须报通道关闭");
        assert!(matches!(error, PlatformError::Io { .. }), "{error:?}");
        assert!(error.to_string().contains(CHANNEL), "{error}");
    }

    #[test]
    fn an_applied_result_without_a_geometry_field_is_a_protocol_error() {
        let complete = result(
            9,
            "sid",
            &Reply::Applied(OnlineReport {
                blocks: None,
                block_size: None,
            }),
        );
        assert!(
            decode_result(&complete, 9, "sid").is_ok(),
            "null 几何是合法回执"
        );

        let mut missing = complete.clone();
        missing.as_object_mut().expect("对象").remove("block_size");
        let error = decode_result(&missing, 9, "sid").expect_err("缺字段必须拒绝");
        assert!(error.to_string().contains("block_size"), "{error}");
    }

    fn request(offset: u64, bytes: &[u8]) -> WriteRequest {
        WriteRequest::new(offset, bytes.to_vec()).expect("非空写请求")
    }

    #[test]
    fn write_disk_round_trips_absolute_segments() {
        let frame = write_disk(
            7,
            "sid",
            &[
                request(512, &[0xde, 0xad, 0xbe, 0xef]),
                request(4096, &[0x01]),
            ],
        );
        let (id, writes) = decode_write_disk(&frame, "sid", 8192).expect("帧可解");
        assert_eq!(id, 7);
        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].offset(), 512);
        assert_eq!(writes[0].bytes(), [0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(writes[1].offset(), 4096);
        assert_eq!(writes[1].bytes(), [0x01]);
    }

    #[test]
    fn write_disk_rejects_a_foreign_session_or_bad_hex() {
        let frame = write_disk(1, "sid", &[request(0, &[0x00])]);
        assert!(decode_write_disk(&frame, "other", 4096).is_err());

        let mut bad = write_disk(1, "sid", &[request(0, &[0x00])]);
        bad["writes"][0]["bytes"] = json!("0g");
        assert!(decode_write_disk(&bad, "sid", 4096).is_err());

        let mut odd = write_disk(1, "sid", &[request(0, &[0x00])]);
        odd["writes"][0]["bytes"] = json!("abc");
        assert!(decode_write_disk(&odd, "sid", 4096).is_err());

        let empty = write_disk(1, "sid", &[]);
        assert!(decode_write_disk(&empty, "sid", 4096).is_err());
    }

    #[test]
    fn write_disk_rejects_overlapping_segments() {
        let overlapping = write_disk(1, "sid", &[request(0, &[0x00; 4]), request(2, &[0x01; 4])]);
        assert!(decode_write_disk(&overlapping, "sid", 4096).is_err());
    }

    #[test]
    fn write_disk_rejects_a_segment_past_the_declared_disk() {
        let past = write_disk(1, "sid", &[request(4096, &[0x01])]);
        assert!(decode_write_disk(&past, "sid", 4096).is_err());
        let overflow = write_disk(1, "sid", &[request(u64::MAX, &[0x01])]);
        assert!(decode_write_disk(&overflow, "sid", 4096).is_err());
    }

    #[test]
    fn sanitize_for_log_escapes_format_and_separator_characters() {
        let input = "start\u{00ad}\u{200b}\u{2028}\u{2029}\u{202e}\u{2065}\u{e0001}\u{feff}结束";
        let expected =
            "start\\u{ad}\\u{200b}\\u{2028}\\u{2029}\\u{202e}\u{2065}\\u{e0001}\\u{feff}结束";
        assert_eq!(sanitize_for_log(input), expected);
    }

    #[test]
    fn decode_result_sanitizes_guest_cause_format_characters() {
        let frame = result(
            2,
            "sid",
            &Reply::Failed("bad\u{202e}name\u{2028}next\u{2066}\u{feff}".to_owned()),
        );
        let reply = decode_result(&frame, 2, "sid").expect("failed 帧应可解");
        let Reply::Failed(cause) = reply else {
            panic!("应解成 Failed");
        };
        assert_eq!(cause, "bad\\u{202e}name\\u{2028}next\\u{2066}\\u{feff}");
    }

    #[test]
    fn sanitize_for_log_keeps_pre_character_byte_budget_truncation() {
        let exact = "x".repeat(MAX_LOG_FIELD);
        assert_eq!(sanitize_for_log(&exact), exact);

        let over = format!("{exact}END");
        assert_eq!(sanitize_for_log(&over), format!("{exact}... (truncated)"));

        let crossing = format!("{}\nXYZ", "x".repeat(MAX_LOG_FIELD - 1));
        assert_eq!(
            sanitize_for_log(&crossing),
            format!("{}\\n... (truncated)", "x".repeat(MAX_LOG_FIELD - 1))
        );
    }
}
