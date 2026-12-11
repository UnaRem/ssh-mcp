//! 虚拟屏幕归约器：把 stdout / stderr 的字节流还原成「人眼在 PTY 上看到的行」。
//!
//! 与原始字节日志分开存储：原始缓冲保留字节（含控制序列），这里只保留可见文本。
//! 归约规则：
//!
//! - `\r` 回到行首，后续字符逐列覆写（进度条 `10%\r50%\r100%` 最终只剩 `100%`）；
//! - CSI 序列剥离；其中 `K`（清行）、`J`（2/3 清屏）与列移动 `C` / `D` / `G` 会改变可见文本，
//!   其余（颜色、模式、行级光标移动）直接丢弃；OSC / DCS / SOS / PM / APC 字符串整段丢弃；
//! - `\n` 结束一行；`\r\n` 与 `\n` 等价（`\r` 只把列归零）；
//! - `\t` 展开为空格到下一个 8 列制表位（与常见终端一致，输出里不留裸 `\t`）；
//! - `\b` 只把列回退一格，后续字符覆写该列；不删除字符、不产生控制字符；
//! - 其它 C0 控制字符（铃声、换页等）与 DEL 丢弃；
//! - 每行按到达顺序编号（从 1 开始，单调递增，跨调用不重置）；stdout 与 stderr 共用一个
//!   归约器，因此屏幕行序就是「消息到达顺序」。
//!
//! 已知限制：行级光标移动（CSI `A` / `B` / `H` 等）与滚动区域不模拟，全屏 TUI 的画面不保证；
//! 宽字符按一列计；单行超过 [`MAX_SCREEN_LINE_CHARS`] 后尾部丢弃。

use std::collections::VecDeque;

/// 屏幕保留的行数上限；溢出丢最旧的行，但 `total_lines` 与行号不回退。
pub const MAX_SCREEN_LINES: usize = 10_000;
/// 单行的可见字符上限：无换行的巨大输出不会让一行无限膨胀。
pub const MAX_SCREEN_LINE_CHARS: usize = 32 * 1024;
/// 制表位宽度。
const TAB_WIDTH: usize = 8;

/// 屏幕上一行可见文本。`seq` 从 1 开始递增。
#[derive(Debug)]
struct ScreenLine {
    seq: u64,
    chars: Vec<char>,
}

/// 转义序列的解析状态。跨越网络分块时状态会保留，序列被拆开也认得出来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Escape {
    /// 普通文本。
    Ground,
    /// 刚读到 ESC，等待下一个字节决定序列类型。
    Esc,
    /// CSI：`ESC [ 参数 中间字节 终止字节`。
    Csi,
    /// 带一个中间字节的两字符序列：`ESC ( B` 之类。
    Charset,
    /// OSC / DCS / SOS / PM / APC 字符串，直到 BEL 或 `ESC \`。
    String,
    /// 字符串里刚读到 ESC，等待可能的 `\`。
    StringEsc,
}

/// 按行拆分的屏幕视图，供 Web 观察页使用。
///
/// `cursor` 是本次最后一行（含尚未结束的当前行）的序号；`partial` 为真表示
/// `lines` 的最后一条仍是未换行结束的当前行，后续更新会重复下发同一条以覆盖它。
#[derive(Debug)]
pub struct ScreenLines {
    pub cursor: u64,
    pub total_lines: u64,
    pub lines: Vec<String>,
    pub partial: bool,
}

/// 一次读屏的结果。行号在每行创建时分配，行长变化不改变行号。
#[derive(Debug)]
pub struct ScreenPage {
    /// 本次返回的最后一行序号；没有返回任何行时给当前游标位置（屏幕累计行数）。
    pub cursor: u64,
    /// 屏幕累计创建过的行数（含尚未换行结束的当前行），不受环形缓冲溢出影响。
    pub total_lines: u64,
    /// 拼接后的可见文本：已结束的行各带一个 `\n`，尚未换行结束的当前行不带。
    pub text: String,
    /// 本次实际返回的行数（含当前未结束的行）。
    pub line_count: usize,
}

/// 每个终端一份的可见屏幕。
#[derive(Debug)]
pub struct ScreenBuffer {
    /// 已经由换行结束的行。
    lines: VecDeque<ScreenLine>,
    /// 当前行的可见字符。
    current: Vec<char>,
    /// 当前行已分配的序号；尚未写入任何可见字符时为 None。
    current_seq: Option<u64>,
    /// 当前行内的光标列。
    column: usize,
    /// 累计创建过的行数，也就是最后一个已分配的序号。
    total_lines: u64,
    /// 尚未解码的字节（可能是不完整的多字节 UTF-8）。
    raw: Vec<u8>,
    state: Escape,
    /// CSI 的参数/中间字节，等终止字节到了再解释。
    csi: String,
}

impl ScreenBuffer {
    pub fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            current: Vec::new(),
            current_seq: None,
            column: 0,
            total_lines: 0,
            raw: Vec::new(),
            state: Escape::Ground,
            csi: String::new(),
        }
    }

    /// 喂入一段字节（stdout 或 stderr，谁先到谁先进）。
    pub fn push_bytes(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.raw.extend_from_slice(data);
        loop {
            match std::str::from_utf8(&self.raw) {
                Ok(text) => {
                    let owned = text.to_owned();
                    self.raw.clear();
                    self.push_str(&owned);
                    return;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        let mut chunk = String::new();
                        // 前面 valid 字节已经被校验为合法 UTF-8。
                        if let Ok(text) = std::str::from_utf8(&self.raw[..valid]) {
                            chunk.push_str(text);
                        }
                        self.raw.drain(..valid);
                        self.push_str(&chunk);
                    }
                    match error.error_len() {
                        // 末尾是多字节字符的前半段：留着等下一块。
                        None => return,
                        Some(length) => {
                            let length = length.min(self.raw.len()).max(1);
                            self.raw.drain(..length);
                            self.push_str("\u{FFFD}");
                        }
                    }
                }
            }
        }
    }

    /// 取屏幕内容：`since` 给定时只取行号更大的行，否则取末尾 `limit_lines` 行。
    /// 两者都受 `max_bytes` 限制。
    pub fn snapshot(&self, since: Option<u64>, limit_lines: usize, max_bytes: usize) -> ScreenPage {
        let committed = self.lines.len();
        let candidates = committed + usize::from(self.current_seq.is_some());
        let start = match since {
            Some(cursor) => self
                .lines
                .iter()
                .position(|line| line.seq > cursor)
                .unwrap_or(committed),
            None => candidates.saturating_sub(limit_lines),
        };

        let mut text = String::new();
        let mut line_count = 0usize;
        let mut last_seq: Option<u64> = None;
        for index in start..candidates {
            let (seq, chars, complete) = match self.lines.get(index) {
                Some(line) => (line.seq, line.chars.as_slice(), true),
                None => match self.current_seq {
                    Some(seq) => (seq, self.current.as_slice(), false),
                    // 当前行序号与候选数一致，正常不会走到这里。
                    None => break,
                },
            };
            let needed =
                chars.iter().map(|ch| ch.len_utf8()).sum::<usize>() + usize::from(complete);
            if text.len() + needed > max_bytes {
                if line_count == 0 {
                    // 单行就超预算：按字符边界截断，仍然返回这一行，避免调用者拿不到任何东西。
                    let budget = max_bytes.saturating_sub(text.len());
                    let mut piece = String::new();
                    for ch in chars {
                        if piece.len() + ch.len_utf8() > budget {
                            break;
                        }
                        piece.push(*ch);
                    }
                    text.push_str(&piece);
                    last_seq = Some(seq);
                    line_count += 1;
                }
                break;
            }
            text.extend(chars.iter());
            if complete {
                text.push('\n');
            }
            last_seq = Some(seq);
            line_count += 1;
        }

        ScreenPage {
            cursor: last_seq.unwrap_or(self.total_lines),
            total_lines: self.total_lines,
            text,
            line_count,
        }
    }

    /// 取屏幕内容并按行拆分，供 Web 观察页的 snapshot 使用。
    ///
    /// 与 [`Self::snapshot`] 相同的行选择与字节预算：`since` 给定时只取行号更大的行，
    /// 否则取末尾 `limit_lines` 行；超预算时少给，绝不拆开已选中的行（第一条超预算时
    /// 按字符边界截断）。每行不带换行符，`partial` 标记最后一条是否尚未结束。
    pub fn snapshot_lines(
        &self,
        since: Option<u64>,
        limit_lines: usize,
        max_bytes: usize,
    ) -> ScreenLines {
        let committed = self.lines.len();
        let candidates = committed + usize::from(self.current_seq.is_some());
        let start = match since {
            Some(cursor) => self
                .lines
                .iter()
                .position(|line| line.seq > cursor)
                .unwrap_or(committed),
            None => candidates.saturating_sub(limit_lines),
        };

        let mut lines: Vec<String> = Vec::new();
        let mut used = 0usize;
        let mut cursor = 0u64;
        let mut partial = false;
        for index in start..candidates {
            let (seq, chars, complete) = match self.lines.get(index) {
                Some(line) => (line.seq, line.chars.as_slice(), true),
                None => match self.current_seq {
                    Some(seq) => (seq, self.current.as_slice(), false),
                    None => break,
                },
            };
            let line_bytes = chars.iter().map(|ch| ch.len_utf8()).sum::<usize>();
            let needed = line_bytes + usize::from(complete);
            if used + needed > max_bytes {
                if lines.is_empty() {
                    // 第一条就放不下：按字符边界截断后仍然给它，避免调用者拿不到任何内容。
                    let budget = max_bytes.saturating_sub(used);
                    let mut piece = String::new();
                    for ch in chars {
                        if piece.len() + ch.len_utf8() > budget {
                            break;
                        }
                        piece.push(*ch);
                    }
                    lines.push(piece);
                    cursor = seq;
                    partial = !complete;
                }
                break;
            }
            lines.push(chars.iter().collect());
            used += needed;
            cursor = seq;
            partial = !complete;
        }
        if lines.is_empty() {
            cursor = self.total_lines;
            partial = false;
        }

        ScreenLines {
            cursor,
            total_lines: self.total_lines,
            lines,
            partial,
        }
    }

    /// 取 `since` 之后的增量行：已结束的行不会重复，未结束的当前行每次都会带上，
    /// 由调用方按 `partial` 覆盖上一次下发的尾部。
    pub fn delta_lines(&self, since: u64) -> ScreenLines {
        let mut lines: Vec<String> = Vec::new();
        let mut cursor = since;
        for (seq, chars) in self.committed_since(since) {
            lines.push(chars.iter().collect());
            cursor = seq;
        }
        let mut partial = false;
        if let Some((_seq, chars)) = self.current_line() {
            lines.push(chars.iter().collect());
            partial = true;
        }
        ScreenLines {
            cursor,
            total_lines: self.total_lines,
            lines,
            partial,
        }
    }

    /// 屏幕累计创建过的行数（含尚未换行结束的当前行），也就是当前游标。
    pub fn total_lines(&self) -> u64 {
        self.total_lines
    }

    /// 等待原语用：按行号递增遍历序号大于 `since` 的**已结束**行。
    /// 已结束行的内容不会再变，调用方可以推进一个检查位置避免重复扫描。
    pub fn committed_since(&self, since: u64) -> impl Iterator<Item = (u64, &[char])> {
        self.lines
            .iter()
            .filter(move |line| line.seq > since)
            .map(|line| (line.seq, line.chars.as_slice()))
    }

    /// 等待原语用：尚未换行结束的当前行；内容会随输出继续变化，需重复检查。
    pub fn current_line(&self) -> Option<(u64, &[char])> {
        self.current_seq.map(|seq| (seq, self.current.as_slice()))
    }

    fn push_str(&mut self, text: &str) {
        for ch in text.chars() {
            self.push_char(ch);
        }
    }

    fn push_char(&mut self, ch: char) {
        match self.state {
            Escape::Ground => self.push_ground(ch),
            Escape::Esc => self.push_esc(ch),
            Escape::Csi => self.push_csi(ch),
            Escape::Charset => self.state = Escape::Ground,
            Escape::String => {
                if ch == '\x07' {
                    self.state = Escape::Ground;
                } else if ch == '\x1b' {
                    self.state = Escape::StringEsc;
                }
            }
            Escape::StringEsc => {
                if ch == '\\' {
                    self.state = Escape::Ground;
                } else if ch != '\x1b' {
                    // ESC 后面不是 `\`：它只是字符串内容，序列继续。
                    self.state = Escape::String;
                }
            }
        }
    }

    fn push_ground(&mut self, ch: char) {
        match ch {
            '\x1b' => self.state = Escape::Esc,
            '\n' => self.newline(),
            '\r' => self.column = 0,
            '\t' => self.tab(),
            '\x08' => self.column = self.column.saturating_sub(1),
            ch if ch.is_control() => {}
            ch => self.write_char(ch),
        }
    }

    fn push_esc(&mut self, ch: char) {
        self.state = match ch {
            '[' => {
                self.csi.clear();
                Escape::Csi
            }
            ']' | 'P' | 'X' | '^' | '_' => Escape::String,
            '(' | ')' | '*' | '+' | '-' | '.' | '/' => Escape::Charset,
            // ESC 7 / ESC 8 / ESC = 等单字节序列：丢弃。
            _ => Escape::Ground,
        };
    }

    fn push_csi(&mut self, ch: char) {
        match ch {
            '0'..='9' | ';' | ':' | '?' | '<' | '=' | '>' => self.csi.push(ch),
            // 中间字节（空格到 /）：忽略但留在序列里。
            ' '..='/' => {}
            '@'..='~' => {
                let params = std::mem::take(&mut self.csi);
                self.state = Escape::Ground;
                self.apply_csi(&params, ch);
            }
            // 非法控制字节：放弃这个序列。
            _ => self.state = Escape::Ground,
        }
    }

    fn apply_csi(&mut self, raw: &str, final_byte: char) {
        let params = raw.trim_start_matches(&['?', '<', '=', '>'][..]);
        let numbers: Vec<usize> = params
            .split(';')
            .filter(|part| !part.is_empty())
            .map(|part| part.parse::<usize>().unwrap_or(0))
            .collect();
        let first = numbers.first().copied();
        match final_byte {
            'K' => self.erase_in_line(first.unwrap_or(0)),
            'J' => {
                if matches!(first, Some(2 | 3)) {
                    self.clear_screen();
                }
            }
            'C' => {
                let amount = first.unwrap_or(1);
                self.column = self
                    .column
                    .saturating_add(amount)
                    .min(MAX_SCREEN_LINE_CHARS);
            }
            'D' => {
                let amount = first.unwrap_or(1);
                self.column = self.column.saturating_sub(amount);
            }
            'G' => {
                let column = first.unwrap_or(1);
                self.column = column.saturating_sub(1).min(MAX_SCREEN_LINE_CHARS);
            }
            // 颜色（m）、模式（h/l）、行级光标移动等不改变已写入的可见字符。
            _ => {}
        }
    }

    fn newline(&mut self) {
        let seq = match self.current_seq {
            Some(seq) => seq,
            None => {
                self.total_lines += 1;
                self.total_lines
            }
        };
        let chars = std::mem::take(&mut self.current);
        self.lines.push_back(ScreenLine { seq, chars });
        self.current_seq = None;
        self.column = 0;
        while self.lines.len() > MAX_SCREEN_LINES {
            self.lines.pop_front();
        }
    }

    fn tab(&mut self) {
        let target = (self.column / TAB_WIDTH + 1) * TAB_WIDTH;
        while self.column < target {
            if self.column >= MAX_SCREEN_LINE_CHARS {
                return;
            }
            self.write_char(' ');
        }
    }

    fn write_char(&mut self, ch: char) {
        if self.column >= MAX_SCREEN_LINE_CHARS {
            return;
        }
        if self.current_seq.is_none() {
            self.total_lines += 1;
            self.current_seq = Some(self.total_lines);
        }
        if self.column < self.current.len() {
            self.current[self.column] = ch;
        } else {
            while self.current.len() < self.column {
                self.current.push(' ');
            }
            self.current.push(ch);
        }
        self.column += 1;
    }

    /// CSI `K`：0 清光标到行尾，1 清行首到光标（含光标），2 清整行。
    fn erase_in_line(&mut self, mode: usize) {
        match mode {
            0 => {
                if self.column < self.current.len() {
                    self.current.truncate(self.column);
                }
            }
            1 => {
                let end = self.column.min(self.current.len().saturating_sub(1));
                if !self.current.is_empty() {
                    for ch in self.current.iter_mut().take(end + 1) {
                        *ch = ' ';
                    }
                }
            }
            2 => self.current.clear(),
            _ => {}
        }
    }

    /// CSI `J` 2/3：清空屏幕内容。行号与总行数不回退，避免增量游标倒流。
    fn clear_screen(&mut self) {
        self.lines.clear();
        self.current.clear();
        self.current_seq = None;
        self.column = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(buffer: &ScreenBuffer) -> ScreenPage {
        buffer.snapshot(None, 1_000, 256 * 1024)
    }

    #[test]
    fn carriage_return_overwrites_progress_bar() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"10%\r50%\r100%\n");
        let page = page(&buffer);
        assert_eq!(page.text, "100%\n");
        assert_eq!(page.line_count, 1);
        assert_eq!(page.cursor, 1);
        assert_eq!(page.total_lines, 1);
    }

    #[test]
    fn sgr_and_osc_sequences_are_stripped() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"\x1b[31mred\x1b[0m\n");
        buffer.push_bytes(b"\x1b]0;window title\x07plain\n");
        buffer.push_bytes(b"\x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\\n");
        let page = page(&buffer);
        assert_eq!(page.text, "red\nplain\nlink\n");
        assert!(!page.text.contains('\x1b'));
    }

    #[test]
    fn erase_in_line_truncates_visible_text() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"abcdef\r\x1b[K\n");
        buffer.push_bytes(b"abc\r\x1b[2Kdef\n");
        let page = page(&buffer);
        assert_eq!(page.text, "\ndef\n");
    }

    #[test]
    fn tab_expands_to_next_tab_stop_and_backspace_overwrites() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"a\tb\n");
        buffer.push_bytes(b"ab\x08c\n");
        let page = page(&buffer);
        assert_eq!(page.text, "a       b\nac\n");
        assert!(!page.text.contains('\t'));
        assert!(!page.text.contains('\x08'));
    }

    #[test]
    fn blank_lines_are_kept_and_numbered() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"a\n\nb");
        let page = page(&buffer);
        assert_eq!(page.text, "a\n\nb");
        assert_eq!(page.line_count, 3);
        assert_eq!(page.cursor, 3);
        assert_eq!(page.total_lines, 3);
    }

    #[test]
    fn split_utf8_and_split_escape_survive_chunk_boundaries() {
        let mut buffer = ScreenBuffer::new();
        let text = "汉\x1b[31m字\n".to_string();
        let bytes = text.as_bytes();
        for chunk in bytes.chunks(2) {
            buffer.push_bytes(chunk);
        }
        let page = page(&buffer);
        assert_eq!(page.text, "汉字\n");
    }

    #[test]
    fn cursor_is_monotonic_and_incremental_reads_only_return_new_lines() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"a\nb\n");
        let first = buffer.snapshot(None, 100, 256 * 1024);
        assert_eq!(first.text, "a\nb\n");
        assert_eq!(first.cursor, 2);

        buffer.push_bytes(b"c\n");
        let incremental = buffer.snapshot(Some(first.cursor), 100, 256 * 1024);
        assert_eq!(incremental.text, "c\n");
        assert_eq!(incremental.cursor, 3);
        assert_eq!(incremental.line_count, 1);

        let nothing_new = buffer.snapshot(Some(incremental.cursor), 100, 256 * 1024);
        assert_eq!(nothing_new.text, "");
        assert_eq!(nothing_new.line_count, 0);
        assert_eq!(nothing_new.cursor, 3);
    }

    #[test]
    fn lines_limit_only_applies_without_cursor() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"a\nb\nc\n");
        let tail = buffer.snapshot(None, 2, 256 * 1024);
        assert_eq!(tail.text, "b\nc\n");
        assert_eq!(tail.line_count, 2);
        assert_eq!(tail.cursor, 3);

        let all = buffer.snapshot(Some(0), 1, 256 * 1024);
        assert_eq!(all.text, "a\nb\nc\n");
        assert_eq!(all.line_count, 3);
    }

    #[test]
    fn byte_budget_truncates_without_losing_the_line() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes("abcdefghij\n".as_bytes());
        let page = buffer.snapshot(None, 100, 5);
        assert_eq!(page.text, "abcde");
        assert_eq!(page.line_count, 1);
        assert_eq!(page.cursor, 1);
    }

    #[test]
    fn ring_overflow_keeps_total_lines_monotonic() {
        let mut buffer = ScreenBuffer::new();
        for index in 0..MAX_SCREEN_LINES + 5 {
            buffer.push_bytes(format!("{index}\n").as_bytes());
        }
        let page = buffer.snapshot(None, MAX_SCREEN_LINES, 256 * 1024);
        assert_eq!(page.total_lines, (MAX_SCREEN_LINES + 5) as u64);
        assert_eq!(page.cursor, page.total_lines);
        assert_eq!(page.line_count, MAX_SCREEN_LINES);
    }

    #[test]
    fn clear_screen_resets_visible_text_but_not_line_numbers() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"old\n");
        buffer.push_bytes(b"\x1b[2J");
        buffer.push_bytes(b"new\n");
        let page = page(&buffer);
        assert_eq!(page.text, "new\n");
        assert_eq!(page.cursor, 2);
        assert_eq!(page.total_lines, 2);
    }

    #[test]
    fn comma_separated_csi_parameters_use_the_first_value() {
        let mut buffer = ScreenBuffer::new();
        // 光标左移 2 列后覆写，前两列保留。
        buffer.push_bytes(b"abcd\x1b[2Dxy\n");
        let page = page(&buffer);
        assert_eq!(page.text, "abxy\n");
    }
}
