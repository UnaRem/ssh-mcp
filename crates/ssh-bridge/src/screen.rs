//! 虚拟屏幕归约器：把 stdout / stderr 的字节流还原成「人眼在 PTY 上看到的行」。
//!
//! 与原始字节日志分开存储：原始缓冲保留字节（含控制序列），这里只保留可见文本。
//! 归约规则：
//!
//! - `\r` 回到行首，后续字符逐列覆写（进度条 `10%\r50%\r100%` 最终只剩 `100%`）；
//! - CSI 序列剥离；其中 `K`（清行）、`J`（2/3 清屏）与列移动 `C` / `D` / `G` 会改变可见文本，
//!   其余（行级光标移动等）直接丢弃；`m`（SGR）解析为字符样式，随行下发为**样式段**；
//!   OSC 8 超链接按安全 scheme 白名单保留，其余 OSC / DCS / SOS / PM / APC 字符串整段丢弃；
//! - `\n` 结束一行；`\r\n` 与 `\n` 等价（`\r` 只把列归零）；
//! - `\t` 展开为空格到下一个 8 列制表位（与常见终端一致，输出里不留裸 `\t`）；
//! - `\b` 只把列回退一格，后续字符覆写该列；不删除字符、不产生控制字符；
//! - 其它 C0 控制字符（铃声、换页等）与 DEL 丢弃；
//! - 每行按到达顺序编号（从 1 开始，单调递增，跨调用不重置）；stdout 与 stderr 共用一个
//!   归约器，因此屏幕行序就是「消息到达顺序」，但每个字符保留自己的**流来源**。
//!
//! 已知限制：行级光标移动（CSI `A` / `B` / `H` 等）与滚动区域不模拟，全屏 TUI 的画面不保证；
//! 宽字符按一列计；单行超过 [`MAX_SCREEN_LINE_CHARS`] 后尾部丢弃。

use std::collections::{HashMap, VecDeque};

use serde::Serialize;

/// 屏幕保留的行数上限；溢出丢最旧的行，但 `total_lines` 与行号不回退。
pub const MAX_SCREEN_LINES: usize = 10_000;
/// 单行的可见字符上限：无换行的巨大输出不会让一行无限膨胀。
pub const MAX_SCREEN_LINE_CHARS: usize = 32 * 1024;
/// 单行最多下发的样式段数；超限后余下字符沿用当前段属性直到行尾。
pub const MAX_RUNS_PER_LINE: usize = 128;
/// 单个 OSC 字符串累计字符上限；超限后仍消费到终止符，但整段忽略。
const MAX_OSC_CHARS: usize = 2048;
/// 单个 OSC 8 链接 URI 的长度上限（字节）。
const MAX_LINK_BYTES: usize = 1024;
/// 单行样式段里所有链接 URI 的合计长度上限（字节）。
const MAX_LINK_BYTES_PER_LINE: usize = 4096;
/// 缓冲内驻留的样式键上限；超出后新样式回退到同来源的默认样式。
const MAX_STYLES: usize = 1024;
/// 制表位宽度。
const TAB_WIDTH: usize = 8;

const ATTR_BOLD: u16 = 1 << 0;
const ATTR_DIM: u16 = 1 << 1;
const ATTR_ITALIC: u16 = 1 << 2;
const ATTR_UNDERLINE: u16 = 1 << 3;
const ATTR_INVERSE: u16 = 1 << 4;
const ATTR_HIDDEN: u16 = 1 << 5;
const ATTR_STRIKE: u16 = 1 << 6;
const ATTR_OVERLINE: u16 = 1 << 7;

const ATTR_LIST: [(u16, &str); 8] = [
    (ATTR_BOLD, "bold"),
    (ATTR_DIM, "dim"),
    (ATTR_ITALIC, "italic"),
    (ATTR_UNDERLINE, "underline"),
    (ATTR_INVERSE, "inverse"),
    (ATTR_HIDDEN, "hidden"),
    (ATTR_STRIKE, "strike"),
    (ATTR_OVERLINE, "overline"),
];

/// 输出的流来源（stdout / stderr）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StreamSource {
    #[default]
    Stdout,
    Stderr,
}

impl StreamSource {
    /// 默认来源（stdout）在样式段 JSON 中省略 `src` 字段。
    pub fn is_stdout(&self) -> bool {
        matches!(self, Self::Stdout)
    }
}

impl Serialize for StreamSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Stdout => serializer.serialize_str("out"),
            Self::Stderr => serializer.serialize_str("err"),
        }
    }
}

/// SGR 颜色：0..15 为 16 色主题索引，16..255 为 xterm 256 索引，真彩按 `#rrggbb` 下发。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Color {
    Index(u8),
    Rgb(u8, u8, u8),
}

impl Serialize for Color {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::Index(index) => serializer.serialize_u8(index),
            Self::Rgb(red, green, blue) => {
                serializer.serialize_str(&format!("#{red:02x}{green:02x}{blue:02x}"))
            }
        }
    }
}

/// 一行内属性与流来源相同的连续片段。`len` 以 UTF-16 码元计，与页面 JS 索引一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StyleRun {
    pub len: usize,
    #[serde(skip_serializing_if = "StreamSource::is_stdout")]
    pub src: StreamSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<Color>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underline_color: Option<Color>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attrs: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// 当前生效的 SGR / OSC 8 属性（不含流来源）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
struct StyleProps {
    fg: Option<Color>,
    bg: Option<Color>,
    underline_color: Option<Color>,
    attrs: u16,
    link: Option<String>,
}

/// 缓冲内驻留的完整样式键：属性 + 流来源。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StyleKey {
    props: StyleProps,
    src: StreamSource,
}

impl StyleKey {
    fn default_key() -> Self {
        Self {
            props: StyleProps::default(),
            src: StreamSource::Stdout,
        }
    }
}

/// 屏幕上一行可见文本。`seq` 从 1 开始递增。
#[derive(Debug)]
struct ScreenLine {
    seq: u64,
    chars: Vec<char>,
    /// 与 `chars` 等长的样式 id；为空表示整行默认样式（stdout、无 SGR）。
    styles: Vec<u16>,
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
    /// OSC 字符串，捕获内容直到 BEL 或 `ESC \`（用于 OSC 8）。
    Osc,
    /// OSC 字符串里刚读到 ESC，等待可能的 `\`。
    OscEsc,
    /// DCS / SOS / PM / APC 字符串，直到 BEL 或 `ESC \`，内容整段丢弃。
    String,
    /// 字符串里刚读到 ESC，等待可能的 `\`。
    StringEsc,
}

/// 按行拆分的屏幕视图，供 Web 观察页使用。
///
/// `cursor` 是本次最后一行（含尚未结束的当前行）的序号；`partial` 为真表示
/// `lines` 的最后一条仍是未换行结束的当前行，后续更新会重复下发同一条以覆盖它。
/// `seqs` 与 `lines` 等长；`runs` 与 `lines` 等长，整行默认样式时为 `None`。
#[derive(Debug)]
pub struct ScreenLines {
    pub cursor: u64,
    pub total_lines: u64,
    pub lines: Vec<String>,
    pub partial: bool,
    pub seqs: Vec<u64>,
    pub runs: Vec<Option<Vec<StyleRun>>>,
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
    /// 与 `current` 等长的样式 id；为空表示整行默认样式。
    current_styles: Vec<u16>,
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
    /// 当前解析中的 OSC 内容与长度（超限后整段忽略）。
    osc: String,
    osc_len: usize,
    osc_overflow: bool,
    /// 样式 id 驻留表：索引即 id，0 恒为「stdout + 无 SGR」默认样式。
    resolved: Vec<StyleKey>,
    style_ids: HashMap<StyleKey, u16>,
    /// 当前生效的 SGR / OSC 8 属性与流来源；`active_style` 是二者组合后的样式 id。
    props: StyleProps,
    source: StreamSource,
    active_style: u16,
}

fn runs_budget(runs: &Option<Vec<StyleRun>>) -> usize {
    let Some(runs) = runs else {
        return 0;
    };
    runs.iter()
        .map(|run| {
            32 + run.attrs.iter().map(|attr| attr.len() + 4).sum::<usize>()
                + run.link.as_ref().map_or(0, |link| link.len())
        })
        .sum()
}

impl ScreenBuffer {
    pub fn new() -> Self {
        let default_key = StyleKey::default_key();
        let stderr_key = StyleKey {
            props: StyleProps::default(),
            src: StreamSource::Stderr,
        };
        let mut style_ids = HashMap::new();
        style_ids.insert(default_key.clone(), 0);
        style_ids.insert(stderr_key.clone(), 1);
        Self {
            lines: VecDeque::new(),
            current: Vec::new(),
            current_styles: Vec::new(),
            current_seq: None,
            column: 0,
            total_lines: 0,
            raw: Vec::new(),
            state: Escape::Ground,
            csi: String::new(),
            osc: String::new(),
            osc_len: 0,
            osc_overflow: false,
            resolved: vec![default_key, stderr_key],
            style_ids,
            props: StyleProps::default(),
            source: StreamSource::Stdout,
            active_style: 0,
        }
    }

    /// 喂入一段 stdout 字节（兼容旧调用；stderr 用 [`Self::push_bytes_from`]）。
    pub fn push_bytes(&mut self, data: &[u8]) {
        self.push_bytes_from(data, StreamSource::Stdout);
    }

    /// 喂入一段来自 `source` 的字节（stdout 或 stderr，谁先到谁先进）。
    pub fn push_bytes_from(&mut self, data: &[u8], source: StreamSource) {
        if data.is_empty() {
            return;
        }
        self.source = source;
        self.refresh_active_style();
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
        let mut runs: Vec<Option<Vec<StyleRun>>> = Vec::new();
        let mut seqs: Vec<u64> = Vec::new();
        let mut used = 0usize;
        let mut cursor = 0u64;
        let mut partial = false;
        for index in start..candidates {
            let (seq, chars, styles, complete) = match self.lines.get(index) {
                Some(line) => (
                    line.seq,
                    line.chars.as_slice(),
                    line.styles.as_slice(),
                    true,
                ),
                None => match self.current_seq {
                    Some(seq) => (
                        seq,
                        self.current.as_slice(),
                        self.current_styles.as_slice(),
                        false,
                    ),
                    None => break,
                },
            };
            let line_bytes = chars.iter().map(|ch| ch.len_utf8()).sum::<usize>();
            let line_runs = self.build_runs(chars, styles);
            let needed = line_bytes + usize::from(complete) + runs_budget(&line_runs);
            if used + needed > max_bytes {
                if lines.is_empty() {
                    // 第一条就放不下：按字符边界截断后仍然给它，避免调用者拿不到任何内容。
                    let budget = max_bytes.saturating_sub(used);
                    let mut piece = String::new();
                    let mut kept = 0usize;
                    for ch in chars {
                        if piece.len() + ch.len_utf8() > budget {
                            break;
                        }
                        piece.push(*ch);
                        kept += 1;
                    }
                    let kept_styles = &styles[..kept.min(styles.len())];
                    let kept_chars = &chars[..kept.min(chars.len())];
                    lines.push(piece);
                    runs.push(self.build_runs(kept_chars, kept_styles));
                    seqs.push(seq);
                    cursor = seq;
                    partial = !complete;
                }
                break;
            }
            lines.push(chars.iter().collect());
            runs.push(line_runs);
            seqs.push(seq);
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
            seqs,
            runs,
        }
    }

    /// 取 `since` 之后的增量行：已结束的行不会重复，未结束的当前行每次都会带上，
    /// 由调用方按 `partial` 覆盖上一次下发的尾部。
    pub fn delta_lines(&self, since: u64) -> ScreenLines {
        let mut lines: Vec<String> = Vec::new();
        let mut runs: Vec<Option<Vec<StyleRun>>> = Vec::new();
        let mut seqs: Vec<u64> = Vec::new();
        let mut cursor = since;
        for line in self.lines.iter().filter(|line| line.seq > since) {
            lines.push(line.chars.iter().collect());
            runs.push(self.build_runs(&line.chars, &line.styles));
            seqs.push(line.seq);
            cursor = line.seq;
        }
        let mut partial = false;
        if let Some(seq) = self.current_seq {
            lines.push(self.current.iter().collect());
            runs.push(self.build_runs(&self.current, &self.current_styles));
            seqs.push(seq);
            partial = true;
        }
        ScreenLines {
            cursor,
            total_lines: self.total_lines,
            lines,
            partial,
            seqs,
            runs,
        }
    }

    /// 屏幕累计创建过的行数（含尚未换行结束的当前行），也就是当前游标。
    pub fn total_lines(&self) -> u64 {
        self.total_lines
    }

    /// 把样式 id 驻留为可比较的键；超出驻留上限时回退到同来源的默认样式。
    fn intern_style(&mut self, key: StyleKey) -> u16 {
        if let Some(&id) = self.style_ids.get(&key) {
            return id;
        }
        if self.resolved.len() >= MAX_STYLES {
            let fallback = StyleKey {
                props: StyleProps::default(),
                src: key.src,
            };
            return self.style_ids.get(&fallback).copied().unwrap_or(0);
        }
        let id = self.resolved.len() as u16;
        self.style_ids.insert(key.clone(), id);
        self.resolved.push(key);
        id
    }

    fn refresh_active_style(&mut self) {
        let key = StyleKey {
            props: self.props.clone(),
            src: self.source,
        };
        self.active_style = self.intern_style(key);
    }

    /// 粗略估算一行 styles 的序列化字节开销，用于快照预算。
    fn build_runs(&self, chars: &[char], styles: &[u16]) -> Option<Vec<StyleRun>> {
        if chars.is_empty() {
            return None;
        }
        let mut runs: Vec<StyleRun> = Vec::new();
        let mut has_non_default = false;
        let mut last_id: Option<u16> = None;
        let mut link_bytes_used = 0usize;
        for (index, ch) in chars.iter().enumerate() {
            let id = if styles.is_empty() {
                0
            } else {
                styles.get(index).copied().unwrap_or(0)
            };
            if id != 0 {
                has_non_default = true;
            }
            let wide = ch.len_utf16();
            match last_id {
                Some(previous) if previous == id => {
                    if let Some(run) = runs.last_mut() {
                        run.len += wide;
                    }
                }
                Some(_) if runs.len() >= MAX_RUNS_PER_LINE => {
                    // 超出段上限：余下字符沿用当前段属性，只丢后续样式切换。
                    if let Some(run) = runs.last_mut() {
                        run.len += wide;
                    }
                }
                _ => {
                    let key = self
                        .resolved
                        .get(id as usize)
                        .cloned()
                        .unwrap_or_else(StyleKey::default_key);
                    let attrs: Vec<&'static str> = ATTR_LIST
                        .iter()
                        .filter(|(bit, _)| key.props.attrs & bit != 0)
                        .map(|(_, name)| *name)
                        .collect();
                    let mut link = key.props.link.clone();
                    if let Some(candidate) = &link {
                        if link_bytes_used + candidate.len() > MAX_LINK_BYTES_PER_LINE {
                            link = None;
                        } else {
                            link_bytes_used += candidate.len();
                        }
                    }
                    runs.push(StyleRun {
                        len: wide,
                        src: key.src,
                        fg: key.props.fg,
                        bg: key.props.bg,
                        underline_color: key.props.underline_color,
                        attrs,
                        link,
                    });
                    last_id = Some(id);
                }
            }
        }
        has_non_default.then_some(runs)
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
            Escape::Osc => {
                if ch == '\x07' {
                    self.finish_osc();
                    self.state = Escape::Ground;
                } else if ch == '\x1b' {
                    self.state = Escape::OscEsc;
                } else if !self.osc_overflow {
                    if self.osc_len >= MAX_OSC_CHARS {
                        self.osc_overflow = true;
                        self.osc.clear();
                    } else {
                        self.osc.push(ch);
                        self.osc_len += 1;
                    }
                }
            }
            Escape::OscEsc => {
                if ch == '\\' {
                    self.finish_osc();
                    self.state = Escape::Ground;
                } else if ch != '\x1b' {
                    self.state = Escape::Osc;
                }
            }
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
            ']' => {
                self.osc.clear();
                self.osc_len = 0;
                self.osc_overflow = false;
                Escape::Osc
            }
            'P' | 'X' | '^' | '_' => Escape::String,
            '(' | ')' | '*' | '+' | '-' | '.' | '/' => Escape::Charset,
            // ESC 7 / ESC 8 / ESC = 等单字节序列：丢弃。
            _ => Escape::Ground,
        };
    }

    /// OSC 结束：只处理 OSC 8 超链接（安全 scheme 白名单），其余忽略。
    fn finish_osc(&mut self) {
        if self.osc_overflow {
            self.osc.clear();
            self.osc_overflow = false;
            return;
        }
        let content = std::mem::take(&mut self.osc);
        self.osc_len = 0;
        let Some(rest) = content.strip_prefix("8;") else {
            return;
        };
        let Some((_params, uri)) = rest.split_once(';') else {
            return;
        };
        if uri.is_empty() {
            self.props.link = None;
            self.refresh_active_style();
        } else if uri.len() <= MAX_LINK_BYTES
            && (uri.starts_with("http://") || uri.starts_with("https://"))
            && !uri.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        {
            self.props.link = Some(uri.to_string());
            self.refresh_active_style();
        }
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
        if final_byte == 'm' {
            // 只把纯数字/`;`/`:` 参数的 CSI m 当 SGR；`>4;2m` 之类的私有模式序列忽略。
            if raw.is_empty()
                || raw
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || ch == ';' || ch == ':')
            {
                self.apply_sgr(raw);
            }
            return;
        }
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
            // 模式（h/l）、行级光标移动等不改变已写入的可见字符。
            _ => {}
        }
    }

    /// 解析 SGR（`CSI ... m`）：基础属性、16/256/真彩前景与背景、下划线色。
    /// 兼容 ECMA-48 的分号写法与 ISO 8613-6 的冒号子参数写法；闪烁与未知码忽略。
    fn apply_sgr(&mut self, raw: &str) {
        let items: Vec<&str> = if raw.is_empty() {
            vec!["0"]
        } else {
            raw.split(';').collect()
        };
        let mut index = 0;
        while index < items.len() {
            let item = items[index];
            if item.contains(':') {
                self.apply_sgr_colon(item);
                index += 1;
                continue;
            }
            let code = if item.is_empty() {
                0
            } else {
                item.parse::<u32>().unwrap_or(0)
            };
            if matches!(code, 38 | 48 | 58) {
                let mode = items
                    .get(index + 1)
                    .and_then(|part| part.parse::<u32>().ok());
                match mode {
                    Some(5) => {
                        if let Some(value) = items
                            .get(index + 2)
                            .and_then(|part| part.parse::<u32>().ok())
                        {
                            self.set_extended_color(code, Color::Index(value.min(255) as u8));
                        }
                        index += 3;
                    }
                    Some(2) => {
                        let red = items
                            .get(index + 2)
                            .and_then(|part| part.parse::<u32>().ok());
                        let green = items
                            .get(index + 3)
                            .and_then(|part| part.parse::<u32>().ok());
                        let blue = items
                            .get(index + 4)
                            .and_then(|part| part.parse::<u32>().ok());
                        if let (Some(red), Some(green), Some(blue)) = (red, green, blue) {
                            self.set_extended_color(
                                code,
                                Color::Rgb(
                                    red.min(255) as u8,
                                    green.min(255) as u8,
                                    blue.min(255) as u8,
                                ),
                            );
                        }
                        index += 5;
                    }
                    _ => index += 1,
                }
                continue;
            }
            match code {
                0 => {
                    // SGR 0 重置属性，但 OSC 8 链接由自己的空 URI 序列关闭。
                    self.props = StyleProps {
                        link: self.props.link.take(),
                        ..StyleProps::default()
                    };
                }
                1 => self.props.attrs |= ATTR_BOLD,
                2 => self.props.attrs |= ATTR_DIM,
                3 => self.props.attrs |= ATTR_ITALIC,
                4 | 21 => self.props.attrs |= ATTR_UNDERLINE,
                7 => self.props.attrs |= ATTR_INVERSE,
                8 => self.props.attrs |= ATTR_HIDDEN,
                9 => self.props.attrs |= ATTR_STRIKE,
                22 => self.props.attrs &= !(ATTR_BOLD | ATTR_DIM),
                23 => self.props.attrs &= !ATTR_ITALIC,
                24 => self.props.attrs &= !ATTR_UNDERLINE,
                27 => self.props.attrs &= !ATTR_INVERSE,
                28 => self.props.attrs &= !ATTR_HIDDEN,
                29 => self.props.attrs &= !ATTR_STRIKE,
                39 => self.props.fg = None,
                49 => self.props.bg = None,
                53 => self.props.attrs |= ATTR_OVERLINE,
                55 => self.props.attrs &= !ATTR_OVERLINE,
                59 => self.props.underline_color = None,
                30..=37 => self.props.fg = Some(Color::Index((code - 30) as u8)),
                90..=97 => self.props.fg = Some(Color::Index((code - 90 + 8) as u8)),
                40..=47 => self.props.bg = Some(Color::Index((code - 40) as u8)),
                100..=107 => self.props.bg = Some(Color::Index((code - 100 + 8) as u8)),
                _ => {}
            }
            index += 1;
        }
        self.refresh_active_style();
    }

    fn apply_sgr_colon(&mut self, item: &str) {
        let parts: Vec<&str> = item.split(':').collect();
        let code = parts
            .first()
            .and_then(|part| part.parse::<u32>().ok())
            .unwrap_or(0);
        match code {
            4 => {
                if parts.get(1).is_some_and(|part| *part == "0") {
                    self.props.attrs &= !ATTR_UNDERLINE;
                } else {
                    self.props.attrs |= ATTR_UNDERLINE;
                }
            }
            38 | 48 | 58 => {
                let mode = parts.get(1).and_then(|part| part.parse::<u32>().ok());
                match mode {
                    Some(5) => {
                        if let Some(value) = parts.get(2).and_then(|part| part.parse::<u32>().ok())
                        {
                            self.set_extended_color(code, Color::Index(value.min(255) as u8));
                        }
                    }
                    Some(2) => {
                        // 兼容 `38:2:r:g:b` 与带色彩空间占位的 `38:2::r:g:b`：取最后三个数字。
                        let numbers: Vec<u32> = parts[2..]
                            .iter()
                            .filter_map(|part| part.parse::<u32>().ok())
                            .collect();
                        if numbers.len() >= 3 {
                            let tail = &numbers[numbers.len() - 3..];
                            self.set_extended_color(
                                code,
                                Color::Rgb(
                                    tail[0].min(255) as u8,
                                    tail[1].min(255) as u8,
                                    tail[2].min(255) as u8,
                                ),
                            );
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn set_extended_color(&mut self, code: u32, color: Color) {
        match code {
            38 => self.props.fg = Some(color),
            48 => self.props.bg = Some(color),
            58 => self.props.underline_color = Some(color),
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
        let mut styles = std::mem::take(&mut self.current_styles);
        if styles.iter().all(|&id| id == 0) {
            styles.clear();
        }
        self.lines.push_back(ScreenLine { seq, chars, styles });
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
        let style = self.active_style;
        if self.column < self.current.len() {
            self.current[self.column] = ch;
            if !self.current_styles.is_empty() {
                self.current_styles[self.column] = style;
            } else if style != 0 {
                self.current_styles = vec![0; self.current.len()];
                self.current_styles[self.column] = style;
            }
        } else {
            while self.current.len() < self.column {
                self.current.push(' ');
                if !self.current_styles.is_empty() {
                    self.current_styles.push(0);
                }
            }
            self.current.push(ch);
            if style != 0 {
                if self.current_styles.is_empty() {
                    self.current_styles = vec![0; self.current.len() - 1];
                }
                self.current_styles.push(style);
            } else if !self.current_styles.is_empty() {
                self.current_styles.push(0);
            }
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
                if !self.current_styles.is_empty() {
                    self.current_styles.truncate(self.column);
                    if self.current_styles.iter().all(|&id| id == 0) {
                        self.current_styles.clear();
                    }
                }
            }
            1 => {
                let end = self.column.min(self.current.len().saturating_sub(1));
                if !self.current.is_empty() {
                    for ch in self.current.iter_mut().take(end + 1) {
                        *ch = ' ';
                    }
                    if !self.current_styles.is_empty() {
                        for style in self.current_styles.iter_mut().take(end + 1) {
                            *style = 0;
                        }
                        if self.current_styles.iter().all(|&id| id == 0) {
                            self.current_styles.clear();
                        }
                    }
                }
            }
            2 => {
                self.current.clear();
                self.current_styles.clear();
            }
            _ => {}
        }
    }

    /// CSI `J` 2/3：清空屏幕内容。行号与总行数不回退，避免增量游标倒流。
    fn clear_screen(&mut self) {
        self.lines.clear();
        self.current.clear();
        self.current_styles.clear();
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

    fn styled_lines(buffer: &ScreenBuffer) -> ScreenLines {
        buffer.snapshot_lines(None, 1_000, 256 * 1024)
    }

    #[test]
    fn sgr_basic_colors_and_attributes_become_runs() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"\x1b[1;31mERR\x1b[0m ok\n");
        let lines = styled_lines(&buffer);
        assert_eq!(lines.lines, ["ERR ok"]);
        let runs = lines.runs[0].as_ref().expect("有样式时必须下发 runs");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].len, 3);
        assert_eq!(runs[0].fg, Some(Color::Index(1)));
        assert_eq!(runs[0].attrs, vec!["bold"]);
        assert_eq!(runs[0].src, StreamSource::Stdout);
        assert_eq!(runs[1].len, 3);
        assert_eq!(runs[1].fg, None);
        assert!(runs[1].attrs.is_empty());
    }

    #[test]
    fn default_stdout_lines_have_no_runs() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"plain\n");
        let lines = styled_lines(&buffer);
        assert_eq!(lines.lines, ["plain"]);
        assert!(lines.runs[0].is_none());
    }

    #[test]
    fn sgr_256_truecolor_and_colon_forms_are_supported() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(
            b"\x1b[38;5;196ma\x1b[38:2::1:2:3mb\x1b[48;2;10;20;30mc\x1b[58:5:33md\x1b[0m\n",
        );
        let lines = styled_lines(&buffer);
        let runs = lines.runs[0].as_ref().expect("runs");
        assert_eq!(runs.len(), 4);
        assert_eq!(runs[0].fg, Some(Color::Index(196)));
        assert_eq!(runs[1].fg, Some(Color::Rgb(1, 2, 3)));
        assert_eq!(runs[2].bg, Some(Color::Rgb(10, 20, 30)));
        assert_eq!(runs[3].underline_color, Some(Color::Index(33)));
    }

    #[test]
    fn overwrite_updates_style() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"\x1b[31mabc\r\x1b[32mX\n");
        let lines = styled_lines(&buffer);
        assert_eq!(lines.lines, ["Xbc"]);
        let runs = lines.runs[0].as_ref().expect("runs");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].fg, Some(Color::Index(2)));
        assert_eq!(runs[0].len, 1);
        assert_eq!(runs[1].fg, Some(Color::Index(1)));
        assert_eq!(runs[1].len, 2);
    }

    #[test]
    fn mixed_streams_keep_text_and_per_span_source() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"out");
        buffer.push_bytes_from(b"err", StreamSource::Stderr);
        buffer.push_bytes(b"done\n");
        let lines = styled_lines(&buffer);
        assert_eq!(lines.lines, ["outerrdone"]);
        let runs = lines.runs[0].as_ref().expect("stderr 行必须带 runs");
        assert_eq!(runs.len(), 3);
        assert_eq!((runs[0].len, runs[0].src), (3, StreamSource::Stdout));
        assert_eq!((runs[1].len, runs[1].src), (3, StreamSource::Stderr));
        assert_eq!((runs[2].len, runs[2].src), (4, StreamSource::Stdout));
        let value = serde_json::to_value(runs).expect("可序列化");
        assert_eq!(value[0].get("src"), None, "stdout 省略 src");
        assert_eq!(value[1]["src"], "err");
    }

    #[test]
    fn plain_stderr_line_is_marked_and_len_counts_utf16() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes_from("误😀".as_bytes(), StreamSource::Stderr);
        buffer.push_bytes_from(b"\n", StreamSource::Stderr);
        let lines = styled_lines(&buffer);
        assert_eq!(lines.lines, ["误😀"]);
        let runs = lines.runs[0].as_ref().expect("stderr 行必须带 runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].src, StreamSource::Stderr);
        // 误 1 码元 + 😀 2 码元（UTF-16）。
        assert_eq!(runs[0].len, 3);
    }

    #[test]
    fn osc8_links_accept_only_http_and_close_on_empty_uri() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"\x1b]8;;https://example.test/x\x07link\x1b]8;;\x07 tail\n");
        buffer.push_bytes(b"\x1b]8;;javascript:alert(1)\x07bad\x1b]8;;\x07\n");
        buffer.push_bytes(b"\x1b]8;;http://example.test\x1b\\ok\x1b]8;;\x1b\\\n");
        let lines = styled_lines(&buffer);
        assert_eq!(lines.lines, ["link tail", "bad", "ok"]);
        let first = lines.runs[0].as_ref().expect("runs");
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].link.as_deref(), Some("https://example.test/x"));
        assert_eq!(first[1].link, None);
        assert!(lines.runs[1].is_none(), "危险 scheme 不得成为链接");
        assert_eq!(
            lines.runs[2].as_ref().expect("runs")[0].link.as_deref(),
            Some("http://example.test")
        );
    }

    #[test]
    fn non_sgr_private_csi_with_m_does_not_reset_style() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"\x1b[31mred\x1b[>4;2mstill\n");
        let lines = styled_lines(&buffer);
        assert_eq!(lines.lines, ["redstill"]);
        let runs = lines.runs[0].as_ref().expect("runs");
        assert_eq!(runs.len(), 1, "私有序列不应改变样式");
        assert_eq!(runs[0].fg, Some(Color::Index(1)));
        assert!(runs[0].attrs.is_empty());
    }

    #[test]
    fn sgr_off_codes_keep_osc8_link_and_erase_clears_styles() {
        let mut buffer = ScreenBuffer::new();
        buffer.push_bytes(b"\x1b]8;;https://example.test\x07\x1b[1;4mhi\x1b[22;24m!\x1b]8;;\x07\n");
        buffer.push_bytes(b"\x1b[31mabc\x08\x1b[0mX\n");
        buffer.push_bytes(b"\x1b[32mabc\r\x1b[K\n");
        let lines = styled_lines(&buffer);
        assert_eq!(lines.lines, ["hi!", "abX", ""]);
        let first = lines.runs[0].as_ref().expect("runs");
        assert_eq!(first[0].attrs, vec!["bold", "underline"]);
        assert_eq!(first[0].link.as_deref(), Some("https://example.test"));
        assert!(first[1].attrs.is_empty());
        assert_eq!(
            first[1].link.as_deref(),
            Some("https://example.test"),
            "SGR 关闭码不清链接"
        );
        let second = lines.runs[1].as_ref().expect("runs");
        assert_eq!(second[0].len, 2);
        assert_eq!(second[0].fg, Some(Color::Index(1)));
        assert_eq!(second[1].len, 1);
        assert_eq!(second[1].fg, None, "退格覆写后旧样式被替换");
        assert!(lines.runs[2].is_none(), "清行后整行回到默认样式");
    }

    #[test]
    fn overlong_osc8_and_oversized_osc_are_ignored() {
        let mut buffer = ScreenBuffer::new();
        let long_uri = format!("https://example.test/{}", "a".repeat(MAX_LINK_BYTES));
        buffer.push_bytes(format!("\x1b]8;;{long_uri}\x07x\x1b]8;;\x07\n").as_bytes());
        let huge = format!(
            "\x1b]8;;https://example.test/{}\x07",
            "b".repeat(MAX_OSC_CHARS * 2)
        );
        buffer.push_bytes(huge.as_bytes());
        buffer.push_bytes(b"y\x1b]8;;\x07\n");
        let lines = styled_lines(&buffer);
        assert_eq!(lines.lines, ["x", "y"]);
        assert!(lines.runs[0].is_none(), "超长链接 URI 不得成为链接");
        assert!(lines.runs[1].is_none(), "超长 OSC 整段忽略");
    }

    #[test]
    fn style_arena_exhaustion_keeps_stream_source() {
        let mut buffer = ScreenBuffer::new();
        for index in 0..1100usize {
            let red = (index / 256) as u8;
            let green = (index % 256) as u8;
            buffer.push_bytes(format!("\x1b[38;2;{red};{green};0mx\n").as_bytes());
        }
        buffer.push_bytes_from(b"e\n", StreamSource::Stderr);
        let lines = styled_lines(&buffer);
        let last = lines.runs.last().expect("runs");
        let runs = last.as_ref().expect("样式表满后仍保留 stderr 来源");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].src, StreamSource::Stderr);
        assert_eq!(runs[0].fg, None);
    }

    #[test]
    fn snapshot_budget_accounts_for_runs_and_keeps_alignment() {
        let mut buffer = ScreenBuffer::new();
        for index in 0..5 {
            buffer.push_bytes(format!("\x1b[31mline{index}\x1b[0m\n").as_bytes());
        }
        let lines = buffer.snapshot_lines(None, 100, 64);
        assert!(lines.lines.len() < 5, "带样式行的预算必须计入 runs 开销");
        assert!(!lines.lines.is_empty());
        for (text, runs) in lines.lines.iter().zip(&lines.runs) {
            if let Some(runs) = runs {
                let total: usize = runs.iter().map(|run| run.len).sum();
                assert_eq!(total, text.encode_utf16().count());
            }
        }
    }

    #[test]
    fn run_count_is_capped_and_text_is_preserved() {
        let mut buffer = ScreenBuffer::new();
        for index in 0..200usize {
            let color = 31 + (index % 6);
            let ch = (b'a' + (index % 26) as u8) as char;
            buffer.push_bytes(format!("\x1b[{color}m{ch}").as_bytes());
        }
        buffer.push_bytes(b"\n");
        let lines = styled_lines(&buffer);
        let text = &lines.lines[0];
        assert_eq!(text.len(), 200);
        let runs = lines.runs[0].as_ref().expect("runs");
        assert!(runs.len() <= MAX_RUNS_PER_LINE);
        let total: usize = runs.iter().map(|run| run.len).sum();
        assert_eq!(total, text.len(), "段长度之和必须等于行文本长度");
    }
}
