//! 采集侧的两块纯逻辑：ANSI 控制序列清理与「头 + 滚动尾」输出上限。
//!
//! 对齐 `src/agent/exec/ansi.ts` 与 `src/agent/exec/encoding.ts` 的 `createOutputSink`。
//! 执行器档要比的是 stdout / stderr 的**原始字节**，所以清理与截断必须与 Node 逐步一致：
//! ANSI 清理放在采集之前（ESC 全是 ASCII，先清再攒不会破坏多字节字符，也让上限算的是有意义的字节）。

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

/// 流式、跨 chunk 的 ANSI 清理器。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    Csi,
    Str,
    StrEsc,
}

#[derive(Debug, Clone)]
pub struct AnsiStripper {
    state: State,
}

impl Default for AnsiStripper {
    fn default() -> Self {
        Self::new()
    }
}

impl AnsiStripper {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
        }
    }

    /// 喂一块字节，返回已清理的字节（可能是空）。
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len());
        for byte in chunk {
            match self.state {
                State::Ground => {
                    // 只有 ESC 会开启序列；其余字节（含所有 >=0x80 的多字节内容）原样透传
                    if *byte == ESC {
                        self.state = State::Esc;
                    } else {
                        out.push(*byte);
                    }
                }
                State::Esc => {
                    if *byte == ESC {
                        // 连续 ESC：上一个序列作废，重新开始
                        self.state = State::Esc;
                    } else if *byte == 0x5b {
                        self.state = State::Csi;
                    } else if matches!(*byte, 0x5d | 0x50 | 0x58 | 0x5e | 0x5f) {
                        self.state = State::Str;
                    } else {
                        // 单字符 ESC 序列（如 ESC c 复位），扔掉这两个字节
                        self.state = State::Ground;
                    }
                }
                State::Csi => {
                    // CSI 的终止字节是 0x40–0x7E；中间的参数/中间字节全部吞掉
                    if (0x40..=0x7e).contains(byte) {
                        self.state = State::Ground;
                    }
                }
                State::Str => {
                    if *byte == BEL {
                        self.state = State::Ground;
                    } else if *byte == ESC {
                        self.state = State::StrEsc;
                    }
                }
                State::StrEsc => {
                    // ST = ESC '\'；不是反斜杠就继续当字符串内容吞掉
                    self.state = if *byte == 0x5c {
                        State::Ground
                    } else {
                        State::Str
                    };
                }
            }
        }
        out
    }

    /// 收尾：把悬空的不完整序列丢掉（不会补出内容）。
    pub fn flush(&mut self) -> Vec<u8> {
        self.state = State::Ground;
        Vec::new()
    }
}

/// 「头 + 滚动尾」输出上限。
///
/// 达到上限后不再从尾部一路丢弃——报错和汇总几乎总在输出的最后几行，
/// 只留头等于把最该看的那段扔掉；中间被省略的字节数单独记账。
pub struct OutputSink {
    head_limit: usize,
    tail_limit: usize,
    head: Vec<Vec<u8>>,
    tail: Vec<Vec<u8>>,
    head_bytes: usize,
    tail_bytes: usize,
    omitted_bytes: usize,
}

impl OutputSink {
    pub fn new(limit: usize) -> Self {
        Self::with_tail_share(limit, 0.25)
    }

    pub fn with_tail_share(limit: usize, tail_share: f64) -> Self {
        let head_limit = ((limit as f64) * (1.0 - tail_share)).floor().max(0.0) as usize;
        let tail_limit = limit.saturating_sub(head_limit);
        Self {
            head_limit,
            tail_limit,
            head: Vec::new(),
            tail: Vec::new(),
            head_bytes: 0,
            tail_bytes: 0,
            omitted_bytes: 0,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        let mut rest = chunk;
        if self.head_bytes < self.head_limit {
            let room = self.head_limit - self.head_bytes;
            let take = room.min(rest.len());
            if take > 0 {
                self.head.push(rest[..take].to_vec());
                self.head_bytes += take;
                rest = &rest[take..];
            }
        }
        if rest.is_empty() {
            return;
        }
        if self.tail_limit == 0 {
            self.omitted_bytes += rest.len();
            return;
        }
        self.tail.push(rest.to_vec());
        self.tail_bytes += rest.len();
        self.trim_tail();
    }

    /// 把尾部裁回 tailLimit 以内，并且**从行首开始保留**：
    /// 尾部的第一块如果从多字节字符中间开始，后面解码必然走「残缺 UTF-8」分支。
    fn trim_tail(&mut self) {
        while self.tail_bytes > self.tail_limit && !self.tail.is_empty() {
            let first_len = self.tail[0].len();
            let excess = self.tail_bytes - self.tail_limit;
            if first_len <= excess {
                self.tail.remove(0);
                self.tail_bytes -= first_len;
                self.omitted_bytes += first_len;
                continue;
            }
            let newline = self.tail[0][excess..].iter().position(|byte| *byte == 0x0a);
            let cut = match newline {
                None => excess,
                Some(offset) => excess + offset + 1,
            };
            self.tail[0] = self.tail[0][cut..].to_vec();
            self.tail_bytes -= cut;
            self.omitted_bytes += cut;
            break;
        }
    }

    /// 是否真的丢过字节（只是填满上限不算）
    pub fn capped(&self) -> bool {
        self.omitted_bytes > 0
    }

    pub fn omitted_bytes(&self) -> usize {
        self.omitted_bytes
    }

    /// 头部（未截断时就是全部内容）
    pub fn buffer(&self) -> Vec<u8> {
        self.head.concat()
    }

    /// 滚动尾：仅当输出超过上限时才有内容
    pub fn tail(&self) -> Vec<u8> {
        self.tail.concat()
    }
}
