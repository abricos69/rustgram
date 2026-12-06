//! Форматирование текста сообщений: сущности Telegram (жирный, курсив,
//! ссылки, код, спойлеры, цитаты…) → блоки для `StyledText` Slint.
//!
//! Сущности хранятся в базе как есть — TL-сериализация grammers, без новых
//! зависимостей. При показе текст делится на блоки (обычный текст, цитата,
//! блок кода), а стили внутри блока переводятся в markdown, который Slint
//! разбирает в `StyledText`: один элемент на абзац вместо элемента на слово.
//!
//! Сущности Telegram могут пересекаться как угодно, а markdown требует
//! вложенности, поэтому текст режется на отрезки с одинаковым набором стилей,
//! и каждый отрезок открывает и закрывает свои стили сам. Смещения сущностей —
//! в единицах UTF-16 (как у Telegram), здесь они переводятся в байты.

use grammers_client::tl;

/// Встроенный стиль отрезка текста.
#[derive(Clone, Debug, PartialEq)]
pub enum Style {
    Bold,
    Italic,
    Underline,
    Strike,
    Code,
    Spoiler,
    /// Ссылка: адрес или своя схема (`tg-mention:`, `tg-hashtag:`, `tg-user:`, `tg-cmd:`).
    Link(String),
}

/// Стиль на байтовом диапазоне текста.
#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub style: Style,
}

/// Вид блока сообщения.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BlockKind {
    Text,
    Quote,
    /// Блок кода; язык — в [`Block::lang`].
    Pre,
}

/// Блок сообщения: текст и стили внутри него (смещения — от начала блока).
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub kind: BlockKind,
    pub text: String,
    pub spans: Vec<Span>,
    pub lang: String,
}

/// Сущности, которые стоит хранить (служебные и неизвестные — нет).
pub fn keep(e: &tl::enums::MessageEntity) -> bool {
    use tl::enums::MessageEntity as E;
    !matches!(
        e,
        E::Unknown(_) | E::DiffInsert(_) | E::DiffReplace(_) | E::DiffDelete(_) | E::FormattedDate(_)
    )
}

/// Сущности сообщения в байты для базы (пусто — форматирования нет).
pub fn pack(entities: &[tl::enums::MessageEntity]) -> Vec<u8> {
    use tl::Serializable;
    let kept: Vec<tl::enums::MessageEntity> = entities.iter().filter(|e| keep(e)).cloned().collect();
    if kept.is_empty() { Vec::new() } else { kept.to_bytes() }
}

fn unpack(blob: &[u8]) -> Vec<tl::enums::MessageEntity> {
    use tl::Deserializable;
    if blob.is_empty() {
        return Vec::new();
    }
    Vec::<tl::enums::MessageEntity>::from_bytes(blob).unwrap_or_default()
}

/// Байтовые смещения в `text` по смещениям UTF-16: `map[i]` — байт, с которого
/// начинается `i`-я единица UTF-16 (и длина текста в конце).
fn utf16_map(text: &str) -> Vec<usize> {
    let mut map = Vec::with_capacity(text.len() + 1);
    for (b, c) in text.char_indices() {
        for _ in 0..c.len_utf16() {
            map.push(b);
        }
    }
    map.push(text.len());
    map
}

/// Блоки сообщения по тексту и сохранённым сущностям.
pub fn blocks(text: &str, blob: &[u8]) -> Vec<Block> {
    let map = utf16_map(text);
    let at = |u: i32| map[(u.max(0) as usize).min(map.len() - 1)];
    let mut inline = Vec::new();
    // Блочные: (начало, конец, вид, язык).
    let mut block_ranges: Vec<(usize, usize, BlockKind, String)> = Vec::new();
    for e in unpack(blob) {
        use tl::enums::MessageEntity as E;
        let (offset, length) = entity_range(&e);
        let (start, end) = (at(offset), at(offset.saturating_add(length)));
        if start >= end {
            continue;
        }
        let piece = &text[start..end];
        let style = match e {
            E::Bold(_) => Style::Bold,
            E::Italic(_) => Style::Italic,
            E::Underline(_) => Style::Underline,
            E::Strike(_) => Style::Strike,
            E::Spoiler(_) => Style::Spoiler,
            E::Code(_) => Style::Code,
            E::Pre(p) => {
                block_ranges.push((start, end, BlockKind::Pre, p.language));
                continue;
            }
            E::Blockquote(_) => {
                block_ranges.push((start, end, BlockKind::Quote, String::new()));
                continue;
            }
            E::TextUrl(u) => Style::Link(u.url),
            E::Url(_) => Style::Link(if piece.contains("://") { piece.to_string() } else { format!("https://{piece}") }),
            E::Email(_) => Style::Link(format!("mailto:{piece}")),
            E::Phone(_) => Style::Link(format!("tel:{}", piece.replace([' ', '-', '(', ')'], ""))),
            E::Mention(_) => Style::Link(format!("tg-mention:{}", piece.trim_start_matches('@'))),
            E::MentionName(m) => Style::Link(format!("tg-user:{}", m.user_id)),
            E::Hashtag(_) | E::Cashtag(_) => Style::Link(format!("tg-hashtag:{piece}")),
            E::BotCommand(_) => Style::Link(format!("tg-cmd:{piece}")),
            // Свои эмодзи (премиум) — пока их запасной эмодзи из текста.
            _ => continue,
        };
        inline.push(Span { start, end, style });
    }
    // Блоки не пересекаются (так их создаёт Telegram); если всё же — берём первый.
    block_ranges.sort_by_key(|b| b.0);
    let mut out = Vec::new();
    let mut pos = 0;
    let push = |out: &mut Vec<Block>, from: usize, to: usize, kind: BlockKind, lang: String| {
        // Перевод строки на стыке с цитатой или кодом — граница блоков, не текст.
        let mut from = from;
        let mut to = to;
        if kind == BlockKind::Text {
            if from > 0 && text[from..to].starts_with('\n') {
                from += 1;
            }
            if to < text.len() && text[from..to].ends_with('\n') {
                to -= 1;
            }
        }
        if from >= to && kind == BlockKind::Text {
            return;
        }
        let spans = inline
            .iter()
            .filter(|s| s.start < to && s.end > from)
            .map(|s| Span { start: s.start.max(from) - from, end: s.end.min(to) - from, style: s.style.clone() })
            .collect();
        out.push(Block { kind, text: text[from..to].to_string(), spans, lang });
    };
    for (start, end, kind, lang) in block_ranges {
        if start < pos {
            continue;
        }
        if start > pos {
            push(&mut out, pos, start, BlockKind::Text, String::new());
        }
        push(&mut out, start, end, kind, lang);
        pos = end;
    }
    if pos < text.len() || out.is_empty() {
        push(&mut out, pos, text.len(), BlockKind::Text, String::new());
    }
    out
}

fn entity_range(e: &tl::enums::MessageEntity) -> (i32, i32) {
    use tl::enums::MessageEntity as E;
    match e {
        E::Unknown(x) => (x.offset, x.length),
        E::Mention(x) => (x.offset, x.length),
        E::Hashtag(x) => (x.offset, x.length),
        E::BotCommand(x) => (x.offset, x.length),
        E::Url(x) => (x.offset, x.length),
        E::Email(x) => (x.offset, x.length),
        E::Bold(x) => (x.offset, x.length),
        E::Italic(x) => (x.offset, x.length),
        E::Code(x) => (x.offset, x.length),
        E::Pre(x) => (x.offset, x.length),
        E::TextUrl(x) => (x.offset, x.length),
        E::MentionName(x) => (x.offset, x.length),
        E::InputMessageEntityMentionName(x) => (x.offset, x.length),
        E::Phone(x) => (x.offset, x.length),
        E::Cashtag(x) => (x.offset, x.length),
        E::Underline(x) => (x.offset, x.length),
        E::Strike(x) => (x.offset, x.length),
        E::BankCard(x) => (x.offset, x.length),
        E::Spoiler(x) => (x.offset, x.length),
        E::CustomEmoji(x) => (x.offset, x.length),
        E::Blockquote(x) => (x.offset, x.length),
        E::FormattedDate(x) => (x.offset, x.length),
        E::DiffInsert(x) => (x.offset, x.length),
        E::DiffReplace(x) => (x.offset, x.length),
        E::DiffDelete(x) => (x.offset, x.length),
        E::TonAddress(x) => (x.offset, x.length),
    }
}

// ═══════════════════════════ markdown ═══════════════════════════

/// Невидимый символ нулевой ширины у разделителей markdown: с ним `**` всегда
/// открывает и закрывает стиль, что бы ни стояло рядом (пробел, кавычка), — по
/// правилам CommonMark иначе разделитель мог бы остаться звёздочками.
const ZW: char = '\u{200B}';
/// Чем закрыт спойлер, пока его не открыли: «шум», как частицы у Telegram.
const SPOILER_CHAR: char = '▒';

/// Markdown для `StyledText` по отрезку текста и его стилям. Спойлеры, пока
/// `revealed == false`, закрыты «шумом» цвета `spoiler_color` (`#rrggbbaa`).
pub fn markdown(text: &str, spans: &[Span], revealed: bool, spoiler_color: &str) -> String {
    // Границы отрезков: начала и концы стилей и переводы строк.
    let mut cuts: Vec<usize> = vec![0, text.len()];
    for s in spans {
        cuts.push(s.start);
        cuts.push(s.end);
    }
    for (i, c) in text.char_indices() {
        if c == '\n' {
            cuts.push(i);
            cuts.push(i + 1);
        }
    }
    cuts.retain(|&c| c <= text.len() && text.is_char_boundary(c));
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = String::with_capacity(text.len() * 2);
    let mut line_start = true;
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let piece = &text[a..b];
        if piece == "\n" {
            // Пустая строка в markdown пропала бы — в ней неразрывный пробел.
            if line_start {
                out.push('\u{00A0}');
            }
            out.push('\n');
            line_start = true;
            continue;
        }
        let has = |f: &dyn Fn(&Style) -> bool| spans.iter().any(|s| s.start <= a && s.end >= b && f(&s.style));
        let link = spans.iter().rev().find_map(|s| match &s.style {
            Style::Link(u) if s.start <= a && s.end >= b => Some(u.clone()),
            _ => None,
        });
        let spoiler = has(&|s| *s == Style::Spoiler) && !revealed;
        let code = has(&|s| *s == Style::Code) && !spoiler;
        let mut open = String::new();
        let mut close = String::new();
        let mut wrap = |o: &str, c: &str| {
            open.push_str(o);
            close.insert_str(0, c);
        };
        if spoiler {
            wrap(&format!("<font color='{spoiler_color}'>"), "</font>");
        }
        if has(&|s| *s == Style::Underline) {
            wrap("<u>", "</u>");
        }
        if let Some(url) = &link
            && !spoiler
        {
            wrap("[", &format!("](<{}>)", link_dest(url)));
        }
        if has(&|s| *s == Style::Bold) {
            wrap(&format!("**{ZW}"), &format!("{ZW}**"));
        }
        if has(&|s| *s == Style::Italic) {
            wrap(&format!("*{ZW}"), &format!("{ZW}*"));
        }
        if has(&|s| *s == Style::Strike) {
            wrap(&format!("~~{ZW}"), &format!("{ZW}~~"));
        }
        out.push_str(&open);
        if spoiler {
            for c in piece.chars() {
                out.push(if c.is_whitespace() { c } else { SPOILER_CHAR });
            }
        } else if code {
            out.push_str(&code_span(piece));
        } else {
            escape_into(&mut out, piece, line_start);
        }
        out.push_str(&close);
        line_start = false;
    }
    out
}

/// Экранировать текст для markdown: вся ASCII-пунктуация — через `\`, пробелы
/// в начале строки — неразрывные (иначе отступ стал бы блоком кода).
fn escape_into(out: &mut String, text: &str, mut line_start: bool) {
    for c in text.chars() {
        match c {
            ' ' | '\t' if line_start => out.push('\u{00A0}'),
            '\t' => out.push_str("    "),
            c if c.is_ascii_punctuation() => {
                out.push('\\');
                out.push(c);
                line_start = false;
            }
            c => {
                out.push(c);
                line_start = false;
            }
        }
    }
}

/// Встроенный код: содержимое как есть, обрамление — на один `` ` `` длиннее
/// самого длинного ряда обратных кавычек внутри.
fn code_span(text: &str) -> String {
    let (mut longest, mut run) = (0, 0);
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let fence = "`".repeat(longest + 1);
    // Пробел по краям снимается разбором — добавляем, если по краю кавычка или пробел.
    let pad = text.starts_with(['`', ' ']) || text.ends_with(['`', ' ']);
    let p = if pad { " " } else { "" };
    format!("{fence}{p}{text}{p}{fence}")
}

/// Адрес ссылки для `[текст](<адрес>)`: без пробелов, угловых скобок и `\`.
fn link_dest(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for c in url.chars() {
        match c {
            ' ' => out.push_str("%20"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            '\\' => out.push_str("%5C"),
            '\n' | '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Стили диапазона `from..to` со смещениями от его начала.
pub fn clip(spans: &[Span], from: usize, to: usize) -> Vec<Span> {
    spans
        .iter()
        .filter(|s| s.start < to && s.end > from)
        .map(|s| Span { start: s.start.max(from) - from, end: s.end.min(to) - from, style: s.style.clone() })
        .collect()
}

/// `StyledText` по отрезку; если markdown всё же не разобрался — как простой текст.
pub fn styled(text: &str, spans: &[Span], revealed: bool, spoiler_color: &str) -> slint::StyledText {
    // Без стилей и в одну строку — разбирать нечего.
    if spans.is_empty() && !text.contains('\n') {
        return slint::StyledText::from_plain_text(text);
    }
    let md = markdown(text, spans, revealed, spoiler_color);
    slint::StyledText::from_markdown(&md).unwrap_or_else(|e| {
        log::debug!("format: {e}");
        slint::StyledText::from_plain_text(text)
    })
}

/// Есть ли в блоках закрытые спойлеры.
pub fn has_spoiler(blocks: &[Block]) -> bool {
    blocks.iter().any(|b| b.spans.iter().any(|s| s.style == Style::Spoiler))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tl::enums::MessageEntity as E;
    use tl::types as t;

    fn parse(md: &str) -> String {
        let st = slint::StyledText::from_markdown(md).unwrap_or_else(|e| panic!("{md:?}: {e}"));
        format!("{st:?}")
    }

    #[test]
    fn utf16_offsets_become_bytes() {
        // «😀» — две единицы UTF-16 и четыре байта.
        let text = "😀 жирный";
        let blob = pack(&[E::Bold(t::MessageEntityBold { offset: 3, length: 6 })]);
        let b = blocks(text, &blob);
        assert_eq!(b.len(), 1);
        let s = &b[0].spans[0];
        assert_eq!(&b[0].text[s.start..s.end], "жирный");
    }

    #[test]
    fn quotes_and_code_split_into_blocks() {
        let text = "до\nцитата\nпосле\nfn main() {}";
        let blob = pack(&[
            E::Blockquote(t::MessageEntityBlockquote { collapsed: false, offset: 3, length: 6 }),
            E::Pre(t::MessageEntityPre { offset: 16, length: 12, language: "rust".into() }),
        ]);
        let b = blocks(text, &blob);
        let kinds: Vec<_> = b.iter().map(|x| (x.kind, x.text.as_str())).collect();
        assert_eq!(
            kinds,
            [
                (BlockKind::Text, "до"),
                (BlockKind::Quote, "цитата"),
                (BlockKind::Text, "после"),
                (BlockKind::Pre, "fn main() {}"),
            ]
        );
        assert_eq!(b[3].lang, "rust");
    }

    #[test]
    fn markdown_survives_any_text() {
        // Пунктуация, отступы, пустые строки, «markdown» в самом тексте — всё как текст.
        for text in [
            "# не заголовок",
            "1. не список\n- и не этот",
            "    не код\n\n> не цитата",
            "*звёздочки* _подчёркивания_ [скобки](x) <html> &amp; \\ `кавычки`",
            "",
        ] {
            let md = markdown(text, &[], false, "#ffffff80");
            parse(&md);
        }
    }

    #[test]
    fn overlapping_styles_and_tricky_edges_parse() {
        let text = "жирный \"в кавычках\" и курсив";
        let quote_end = text.find(" и").unwrap();
        let italic = text.find('"').unwrap();
        let spans = vec![
            Span { start: 0, end: quote_end, style: Style::Bold },
            Span { start: italic, end: text.len(), style: Style::Italic },
            Span { start: 0, end: "жирный".len(), style: Style::Link("https://example.com/a b".into()) },
        ];
        let md = markdown(text, &spans, false, "#ffffff80");
        let dbg = parse(&md);
        assert!(dbg.contains("Strong") && dbg.contains("Emphasis") && dbg.contains("Link"), "{dbg}");
        // Звёздочек в тексте не осталось.
        assert!(!dbg.contains("**"), "{dbg}");
    }

    #[test]
    fn spoilers_hide_until_revealed_and_code_is_verbatim() {
        let text = "секрет и `код`";
        let spans = vec![
            Span { start: 0, end: "секрет".len(), style: Style::Spoiler },
            Span { start: "секрет и ".len(), end: text.len(), style: Style::Code },
        ];
        let hidden = markdown(text, &spans, false, "#ffffff80");
        assert!(!hidden.contains("секрет") && hidden.contains('▒'), "{hidden}");
        let shown = markdown(text, &spans, true, "#ffffff80");
        assert!(shown.contains("секрет"));
        let dbg = parse(&shown);
        assert!(dbg.contains("Code") && dbg.contains("`код`"), "{dbg}");
    }

    /// Цена разбора: сущности → markdown → `StyledText` для типичного сообщения.
    #[test]
    fn formatting_is_cheap() {
        let text = "Привет! Смотри **важное**: https://example.com/page и @someone #тег, а ещё `код` и спойлер.\nВторая строка с курсивом.";
        let blob = pack(&[
            E::Bold(t::MessageEntityBold { offset: 15, length: 7 }),
            E::Url(t::MessageEntityUrl { offset: 25, length: 24 }),
            E::Mention(t::MessageEntityMention { offset: 52, length: 9 }),
            E::Hashtag(t::MessageEntityHashtag { offset: 62, length: 4 }),
            E::Code(t::MessageEntityCode { offset: 75, length: 5 }),
            E::Italic(t::MessageEntityItalic { offset: 110, length: 8 }),
        ]);
        let t0 = std::time::Instant::now();
        let n = 1000;
        for _ in 0..n {
            for b in blocks(text, &blob) {
                let md = markdown(&b.text, &b.spans, false, "#ffffff80");
                std::hint::black_box(slint::StyledText::from_markdown(&md).unwrap());
            }
        }
        println!("format: {:.1} µs per message", t0.elapsed().as_secs_f64() * 1e6 / n as f64);
    }
}
