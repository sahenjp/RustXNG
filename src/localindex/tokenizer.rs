//! Width-normalizing, script-aware tokenizers for Japanese, Korean and
//! space-separated text.

use std::iter::Peekable;
use std::str::CharIndices;

use tantivy::tokenizer::{
    LowerCaser, NgramTokenizer, TextAnalyzer, Token, TokenStream, Tokenizer, TokenizerManager,
};

/// Character bigrams of schema 3, which also cross spaces and punctuation.
pub(super) const BIGRAM_V3: &str = "bigram";
/// Words, split where the script changes.
pub const PLAIN_V4: &str = "plain_v4";
/// Bigrams inside contiguous CJK and Hangul runs.
pub const CJK_V4: &str = "cjk_v4";

/// Longest indexed word, in characters. Longer ones are encoded data, not words.
const MAX_WORD_CHARS: usize = 40;

/// Makes every tokenizer of every readable schema available to an index.
pub(super) fn register(manager: &TokenizerManager) -> Result<(), String> {
    let bigram = NgramTokenizer::new(2, 2, false).map_err(|error| error.to_string())?;
    manager.register(
        BIGRAM_V3,
        TextAnalyzer::builder(bigram).filter(LowerCaser).build(),
    );
    manager.register(PLAIN_V4, PlainTokenizer::default());
    manager.register(CJK_V4, CjkTokenizer::default());
    Ok(())
}

/// Writing system of a letter or digit, as far as word boundaries depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Script {
    /// Latin, digits and every other script that separates words with spaces.
    Spaced,
    Hiragana,
    Katakana,
    Han,
    Hangul,
}

impl Script {
    fn of(ch: char) -> Option<Self> {
        if ch.is_ascii() {
            return ch.is_ascii_alphanumeric().then_some(Self::Spaced);
        }
        if !ch.is_alphanumeric() {
            return None;
        }
        Some(match ch as u32 {
            0x3041..=0x309f => Self::Hiragana,
            0x30a0..=0x30ff | 0x31f0..=0x31ff => Self::Katakana,
            0x3005..=0x3007 | 0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff => Self::Han,
            0x20000..=0x323af => Self::Han,
            0x1100..=0x11ff | 0x3130..=0x318f | 0xa960..=0xa97f | 0xac00..=0xd7ff => Self::Hangul,
            _ => Self::Spaced,
        })
    }

    pub(super) fn is_cjk(self) -> bool {
        self != Self::Spaced
    }
}

/// Whether the bigram tokenizer finds anything in this text.
pub(super) fn has_bigrams(text: &str) -> bool {
    !text.is_ascii()
        && text
            .chars()
            .any(|ch| Script::of(normalize_width(ch)).is_some_and(Script::is_cjk))
}

/// Half-width forms U+FF61..=U+FF9F in code point order.
const HALF_WIDTH_KANA: [char; 63] = [
    '。', '「', '」', '、', '・', 'ヲ', 'ァ', 'ィ', 'ゥ', 'ェ', 'ォ', 'ャ', 'ュ', 'ョ', 'ッ', 'ー',
    'ア', 'イ', 'ウ', 'エ', 'オ', 'カ', 'キ', 'ク', 'ケ', 'コ', 'サ', 'シ', 'ス', 'セ', 'ソ', 'タ',
    'チ', 'ツ', 'テ', 'ト', 'ナ', 'ニ', 'ヌ', 'ネ', 'ノ', 'ハ', 'ヒ', 'フ', 'ヘ', 'ホ', 'マ', 'ミ',
    'ム', 'メ', 'モ', 'ヤ', 'ユ', 'ヨ', 'ラ', 'リ', 'ル', 'レ', 'ロ', 'ワ', 'ン', '\u{3099}',
    '\u{309a}',
];

fn normalize_width(ch: char) -> char {
    match ch {
        '\u{3000}' => ' ',
        '\u{ff01}'..='\u{ff5e}' => char::from((ch as u32 - 0xfee0) as u8),
        '\u{ff61}'..='\u{ff9f}' => HALF_WIDTH_KANA[ch as usize - 0xff61],
        _ => ch,
    }
}

/// Joins a kana with a following combining (semi-)voiced sound mark.
fn compose_kana(base: char, mark: char) -> Option<char> {
    let code = base as u32;
    // Hiragana and katakana share one layout, 0x60 apart.
    let katakana = match code {
        0x3041..=0x3096 => code + 0x60,
        0x30a1..=0x30f6 => code,
        _ => return None,
    };
    let offset = match (mark, katakana) {
        ('\u{3099}', 0x30a6) => 0x4e,
        ('\u{3099}', 0x30ab..=0x30c1) if katakana % 2 == 1 => 1,
        ('\u{3099}', 0x30c4 | 0x30c6 | 0x30c8) => 1,
        ('\u{3099}', 0x30cf | 0x30d2 | 0x30d5 | 0x30d8 | 0x30db) => 1,
        ('\u{309a}', 0x30cf | 0x30d2 | 0x30d5 | 0x30d8 | 0x30db) => 2,
        _ => return None,
    };
    char::from_u32(code + offset)
}

/// A normalized character with the byte range it came from.
#[derive(Clone, Copy)]
struct Normalized {
    ch: char,
    from: usize,
    to: usize,
}

struct NormalizedChars<'a> {
    chars: Peekable<CharIndices<'a>>,
}

impl<'a> NormalizedChars<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            chars: text.char_indices().peekable(),
        }
    }
}

impl Iterator for NormalizedChars<'_> {
    type Item = Normalized;

    fn next(&mut self) -> Option<Normalized> {
        let (from, raw) = self.chars.next()?;
        let mut item = Normalized {
            ch: normalize_width(raw),
            from,
            to: from + raw.len_utf8(),
        };
        if !item.ch.is_ascii()
            && let Some(&(at, next)) = self.chars.peek()
            && let Some(joined) = compose_kana(item.ch, normalize_width(next))
        {
            self.chars.next();
            item.ch = joined;
            item.to = at + next.len_utf8();
        }
        Some(item)
    }
}

/// Where a run lies in the source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Run {
    pub(super) script: Script,
    /// No separator or spaced word lies between this CJK run and the last one.
    pub(super) glued: bool,
    from: usize,
    to: usize,
    chars: usize,
}

/// Splits text into lowercase runs of a single script.
pub(super) struct Runs<'a> {
    chars: NormalizedChars<'a>,
    pending: Option<(Normalized, Script)>,
    previous_cjk_end: Option<usize>,
}

impl<'a> Runs<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        Self {
            chars: NormalizedChars::new(text),
            pending: None,
            previous_cjk_end: None,
        }
    }

    /// Replaces `text` with the next run.
    pub(super) fn next_into(&mut self, text: &mut String) -> Option<Run> {
        text.clear();
        let (first, script) = self.pending.take().or_else(|| {
            self.chars
                .by_ref()
                .find_map(|item| Script::of(item.ch).map(|script| (item, script)))
        })?;
        let mut run = Run {
            script,
            glued: script.is_cjk() && self.previous_cjk_end == Some(first.from),
            from: first.from,
            to: first.to,
            chars: 1,
        };
        push_lowercase(text, first.ch);
        for item in self.chars.by_ref() {
            let Some(next) = Script::of(item.ch) else {
                break;
            };
            // The prolonged sound mark also lengthens hiragana.
            if next != script && !(item.ch == 'ー' && script == Script::Hiragana) {
                self.pending = Some((item, next));
                break;
            }
            push_lowercase(text, item.ch);
            run.to = item.to;
            run.chars += 1;
        }
        self.previous_cjk_end = script.is_cjk().then_some(run.to);
        Some(run)
    }
}

fn push_lowercase(text: &mut String, ch: char) {
    if ch.is_ascii() {
        text.push(ch.to_ascii_lowercase());
    } else {
        text.extend(ch.to_lowercase());
    }
}

/// Emits the words of [`PLAIN_V4`].
#[derive(Clone, Default)]
pub struct PlainTokenizer {
    token: Token,
}

/// Token stream of [`PlainTokenizer`].
pub struct PlainTokenStream<'a> {
    runs: Runs<'a>,
    token: &'a mut Token,
}

impl Tokenizer for PlainTokenizer {
    type TokenStream<'a> = PlainTokenStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> PlainTokenStream<'a> {
        self.token.reset();
        PlainTokenStream {
            runs: Runs::new(text),
            token: &mut self.token,
        }
    }
}

impl TokenStream for PlainTokenStream<'_> {
    fn advance(&mut self) -> bool {
        while let Some(run) = self.runs.next_into(&mut self.token.text) {
            // A dropped word keeps its position so phrases cannot skip it.
            self.token.position = self.token.position.wrapping_add(1);
            if run.chars <= MAX_WORD_CHARS {
                self.token.offset_from = run.from;
                self.token.offset_to = run.to;
                return true;
            }
        }
        false
    }

    fn token(&self) -> &Token {
        self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        self.token
    }
}

/// Emits the bigrams of [`CJK_V4`].
#[derive(Clone, Default)]
pub struct CjkTokenizer {
    token: Token,
}

/// Token stream of [`CjkTokenizer`].
pub struct CjkTokenStream<'a> {
    chars: NormalizedChars<'a>,
    /// Last character of the current run, and whether a bigram holds it.
    previous: Option<(Normalized, bool)>,
    next_position: usize,
    token: &'a mut Token,
}

impl Tokenizer for CjkTokenizer {
    type TokenStream<'a> = CjkTokenStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> CjkTokenStream<'a> {
        self.token.reset();
        CjkTokenStream {
            chars: NormalizedChars::new(text),
            previous: None,
            next_position: 0,
            token: &mut self.token,
        }
    }
}

impl CjkTokenStream<'_> {
    fn emit(&mut self, first: Normalized, second: Option<Normalized>) {
        self.token.text.clear();
        self.token.text.push(first.ch);
        self.token.offset_from = first.from;
        self.token.offset_to = first.to;
        if let Some(second) = second {
            self.token.text.push(second.ch);
            self.token.offset_to = second.to;
        }
        self.token.position = self.next_position;
        self.next_position += 1;
    }
}

impl TokenStream for CjkTokenStream<'_> {
    fn advance(&mut self) -> bool {
        loop {
            let next = self.chars.next();
            let cjk = next.filter(|item| Script::of(item.ch).is_some_and(Script::is_cjk));
            match (self.previous.take(), cjk) {
                (Some((previous, _)), Some(item)) => {
                    self.previous = Some((item, true));
                    self.emit(previous, Some(item));
                    return true;
                }
                (None, Some(item)) => self.previous = Some((item, false)),
                (Some((previous, paired)), None) => {
                    if !paired {
                        self.emit(previous, None);
                    }
                    // The gap keeps phrases from matching across two runs.
                    self.next_position += 1;
                    if !paired {
                        return true;
                    }
                }
                (None, None) => {}
            }
            if next.is_none() {
                return false;
            }
        }
    }

    fn token(&self) -> &Token {
        self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        self.token
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(mut tokenizer: impl Tokenizer, text: &str) -> Vec<(String, usize)> {
        let mut stream = tokenizer.token_stream(text);
        let mut found = Vec::new();
        while stream.advance() {
            let token = stream.token();
            assert!(text.get(token.offset_from..token.offset_to).is_some());
            found.push((token.text.clone(), token.position));
        }
        found
    }

    fn words(text: &str) -> Vec<String> {
        tokens(PlainTokenizer::default(), text)
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }

    fn grams(text: &str) -> Vec<String> {
        tokens(CjkTokenizer::default(), text)
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }

    #[test]
    fn half_width_kana_compose_with_their_sound_marks() {
        assert_eq!(words("ｶﾞｲﾄﾞ"), ["ガイド"]);
        assert_eq!(words("ﾊﾟｰｻｰ"), ["パーサー"]);
        assert_eq!(words("ｳﾞｧ"), ["ヴァ"]);
        assert_eq!(words("か\u{3099}く"), ["がく"]);
        assert_eq!(words("ｱﾞ"), ["ア"], "a mark that cannot compose is dropped");
    }

    #[test]
    fn long_marks_stay_with_hiragana() {
        assert_eq!(words("らーめんとラーメン"), ["らーめんと", "ラーメン"]);
    }

    #[test]
    fn overlong_words_leave_a_position_gap() {
        let text = format!("a {} b", "x".repeat(MAX_WORD_CHARS + 1));
        assert_eq!(
            tokens(PlainTokenizer::default(), &text),
            [("a".to_string(), 0), ("b".to_string(), 2)]
        );
    }

    #[test]
    fn bigram_positions_jump_between_runs() {
        assert_eq!(
            tokens(CjkTokenizer::default(), "所有権 規則A水"),
            [
                ("所有".to_string(), 0),
                ("有権".to_string(), 1),
                ("規則".to_string(), 3),
                ("水".to_string(), 5),
            ]
        );
    }

    #[test]
    fn text_without_tokens_yields_none() {
        for text in ["", "　", "！？", "\u{3099}"] {
            assert!(words(text).is_empty(), "{text:?}");
            assert!(grams(text).is_empty(), "{text:?}");
        }
        assert!(grams("plain ascii 123").is_empty());
    }
}
