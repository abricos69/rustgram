//! Реакции на сообщения. Хранятся как есть — TL `MessageReactions` в байтах
//! (без списка «кто поставил», он ленте не нужен), в ленте — «чипы» с числом.
//! Своя реакция ставится и снимается сразу локально, ответ сервера потом
//! уточняет счётчики. У обычного аккаунта своя реакция одна.

use grammers_client::tl;

/// Реакция в ленте.
#[derive(Clone, Debug, PartialEq)]
pub struct Chip {
    /// Ключ: `e:<эмодзи>`, `c:<id документа>` (свой эмодзи), `paid` (звёзды).
    pub key: String,
    /// Эмодзи (у своих эмодзи и звёзд — замена).
    pub emoji: String,
    pub count: i32,
    pub chosen: bool,
}

fn key_of(r: &tl::enums::Reaction) -> Option<(String, String)> {
    use tl::enums::Reaction as R;
    match r {
        R::Emoji(e) => Some((format!("e:{}", e.emoticon), e.emoticon.clone())),
        R::CustomEmoji(c) => Some((format!("c:{}", c.document_id), "✨".into())),
        R::Paid => Some(("paid".into(), "⭐".into())),
        R::Empty => None,
    }
}

/// Реакция по ключу (платную щелчком не ставим — это деньги).
pub fn reaction_of(key: &str) -> Option<tl::enums::Reaction> {
    if let Some(e) = key.strip_prefix("e:") {
        return Some(tl::enums::Reaction::Emoji(tl::types::ReactionEmoji { emoticon: e.to_string() }));
    }
    let id = key.strip_prefix("c:")?.parse().ok()?;
    Some(tl::enums::Reaction::CustomEmoji(tl::types::ReactionCustomEmoji { document_id: id }))
}

/// В байты для базы (пусто — реакций нет). Список «кто поставил» не храним.
pub fn pack(r: &tl::enums::MessageReactions) -> Vec<u8> {
    use tl::Serializable;
    let tl::enums::MessageReactions::Reactions(r) = r;
    if r.results.is_empty() {
        return Vec::new();
    }
    let slim = tl::types::MessageReactions {
        min: r.min,
        can_see_list: r.can_see_list,
        reactions_as_tags: r.reactions_as_tags,
        results: r.results.clone(),
        recent_reactions: None,
        top_reactors: None,
    };
    tl::enums::MessageReactions::Reactions(slim).to_bytes()
}

fn unpack(blob: &[u8]) -> Option<tl::types::MessageReactions> {
    use tl::Deserializable;
    if blob.is_empty() {
        return None;
    }
    let tl::enums::MessageReactions::Reactions(r) = tl::enums::MessageReactions::from_bytes(blob).ok()?;
    Some(r)
}

fn counts(r: &tl::types::MessageReactions) -> impl Iterator<Item = &tl::types::ReactionCount> {
    r.results.iter().map(|c| match c {
        tl::enums::ReactionCount::Count(c) => c,
    })
}

/// Реакции сообщения для ленты (порядок — как у сервера: по убыванию).
pub fn chips(blob: &[u8]) -> Vec<Chip> {
    let Some(r) = unpack(blob) else { return Vec::new() };
    counts(&r)
        .filter(|c| c.count > 0)
        .filter_map(|c| {
            let (key, emoji) = key_of(&c.reaction)?;
            Some(Chip { key, emoji, count: c.count, chosen: c.chosen_order.is_some() })
        })
        .collect()
}

/// Новые реакции от сервера. Сокращённые (`min`) не знают, какая реакция наша, —
/// отметку берём из прежних.
pub fn merge(old: &[u8], new: &tl::enums::MessageReactions) -> Vec<u8> {
    let tl::enums::MessageReactions::Reactions(n) = new;
    if !n.min {
        return pack(new);
    }
    let mine: Vec<tl::enums::Reaction> = unpack(old)
        .map(|o| counts(&o).filter(|c| c.chosen_order.is_some()).map(|c| c.reaction.clone()).collect())
        .unwrap_or_default();
    let mut n = n.clone();
    for c in n.results.iter_mut() {
        let tl::enums::ReactionCount::Count(c) = c;
        if mine.contains(&c.reaction) {
            c.chosen_order = Some(0);
        }
    }
    pack(&tl::enums::MessageReactions::Reactions(n))
}

/// Поставить или снять свою реакцию `key`: новые реакции (сразу в ленту) и что
/// отправить серверу (`None` — снять свою).
pub fn toggle(blob: &[u8], key: &str) -> Option<(Vec<u8>, Option<tl::enums::Reaction>)> {
    let target = reaction_of(key)?;
    let mut r = unpack(blob).unwrap_or(tl::types::MessageReactions {
        min: false,
        can_see_list: false,
        reactions_as_tags: false,
        results: Vec::new(),
        recent_reactions: None,
        top_reactors: None,
    });
    let was_mine = counts(&r).any(|c| c.reaction == target && c.chosen_order.is_some());
    // Прежняя своя реакция снимается (у обычного аккаунта она одна).
    for c in r.results.iter_mut() {
        let tl::enums::ReactionCount::Count(c) = c;
        if c.chosen_order.take().is_some() {
            c.count -= 1;
        }
    }
    let send = if was_mine {
        None
    } else {
        match r.results.iter_mut().find_map(|c| {
            let tl::enums::ReactionCount::Count(c) = c;
            (c.reaction == target).then_some(c)
        }) {
            Some(c) => {
                c.count += 1;
                c.chosen_order = Some(0);
            }
            None => r.results.push(tl::enums::ReactionCount::Count(tl::types::ReactionCount {
                chosen_order: Some(0),
                reaction: target.clone(),
                count: 1,
            })),
        }
        Some(target)
    };
    r.results.retain(|c| {
        let tl::enums::ReactionCount::Count(c) = c;
        c.count > 0
    });
    // Как у сервера: больше — раньше.
    r.results.sort_by_key(|c| {
        let tl::enums::ReactionCount::Count(c) = c;
        -c.count
    });
    Some((pack(&tl::enums::MessageReactions::Reactions(r)), send))
}

/// Реакции из списка (эмодзи, число, своя ли) — для демо и тестов.
pub fn from_list(list: &[(&str, i32, bool)]) -> Vec<u8> {
    let results = list
        .iter()
        .filter_map(|&(e, count, mine)| {
            Some(tl::enums::ReactionCount::Count(tl::types::ReactionCount {
                chosen_order: mine.then_some(0),
                reaction: reaction_of(&format!("e:{e}"))?,
                count,
            }))
        })
        .collect();
    pack(&tl::enums::MessageReactions::Reactions(tl::types::MessageReactions {
        min: false,
        can_see_list: false,
        reactions_as_tags: false,
        results,
        recent_reactions: None,
        top_reactors: None,
    }))
}

/// Число на чипе: 1 234 → «1,2K», как в Telegram.
pub fn short_count(n: i32) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f32 / 1e6).replace(".0M", "M").replace('.', ","),
        n if n >= 10_000 => format!("{}K", n / 1000),
        n if n >= 1_000 => format!("{:.1}K", n as f32 / 1e3).replace(".0K", "K").replace('.', ","),
        n => n.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reactions(list: &[(&str, i32, bool)]) -> Vec<u8> {
        from_list(list)
    }

    fn view(blob: &[u8]) -> Vec<(String, i32, bool)> {
        chips(blob).into_iter().map(|c| (c.emoji, c.count, c.chosen)).collect()
    }

    #[test]
    fn toggle_adds_switches_and_removes_own_reaction() {
        let blob = reactions(&[("👍", 3, false), ("🔥", 1, false)]);
        // Своя на 🔥: 2 против 3 — остаётся второй.
        let (b1, send) = toggle(&blob, "e:🔥").unwrap();
        assert!(send.is_some());
        assert_eq!(view(&b1), [("👍".into(), 3, false), ("🔥".into(), 2, true)]);
        // Переключение на 👍: с 🔥 снимается.
        let (b2, _) = toggle(&b1, "e:👍").unwrap();
        assert_eq!(view(&b2), [("👍".into(), 4, true), ("🔥".into(), 1, false)]);
        // Повторный щелчок по своей — снять.
        let (b3, send) = toggle(&b2, "e:👍").unwrap();
        assert!(send.is_none());
        assert_eq!(view(&b3), [("👍".into(), 3, false), ("🔥".into(), 1, false)]);
        // Новая реакция на сообщении без реакций.
        let (b4, _) = toggle(&[], "e:🎉").unwrap();
        assert_eq!(view(&b4), [("🎉".into(), 1, true)]);
        // Платную щелчком не ставим.
        assert!(toggle(&blob, "paid").is_none());
    }

    #[test]
    fn min_updates_keep_own_mark() {
        let old = reactions(&[("❤", 1, true)]);
        let new = tl::enums::MessageReactions::Reactions(tl::types::MessageReactions {
            min: true,
            can_see_list: false,
            reactions_as_tags: false,
            results: vec![tl::enums::ReactionCount::Count(tl::types::ReactionCount {
                chosen_order: None,
                reaction: reaction_of("e:❤").unwrap(),
                count: 2,
            })],
            recent_reactions: None,
            top_reactors: None,
        });
        assert_eq!(view(&merge(&old, &new)), [("❤".into(), 2, true)]);
    }

    #[test]
    fn counts_are_short() {
        assert_eq!(short_count(7), "7");
        assert_eq!(short_count(1_234), "1,2K");
        assert_eq!(short_count(2_000), "2K");
        assert_eq!(short_count(45_600), "45K");
        assert_eq!(short_count(3_100_000), "3,1M");
    }
}
