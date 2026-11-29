//! Tags from a tagger trained on e621, the furry art booru, in this
//! collection's Danbooru names, and how they settle who is in a picture
//! when a Danbooru tagger also looked at it.
//!
//! e621 says how many are in a picture (`solo`, `duo`, `trio`, `group`) apart
//! from their sex (`male`, `female`, `gynomorph`, ...), and judges sex by the
//! body. A Danbooru tagger counts by sex at once (`1girl`, `2boys`) and goes by
//! the face, so it calls a male drawn with a girl's face `1girl`. Danbooru's
//! own rule counts a penis as a boy unless there are breasts or a vulva too
//! (futanari), which is how e621 tags it. e621's taggers also call some drawn
//! girls male, so their count wins only when the body says the same.

use std::collections::{HashMap, HashSet};

use crate::ai_worker::FoundTag;
use crate::figure::{FigureKind, count_tags, is_count_tag};
use crate::model::{Rating, TagCategory};
use crate::rate::floor;

/// The kind of tag in an e621 tagger's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    General,
    Species,
    Character,
    Copyright,
    Meta,
    Lore,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "general" => Self::General,
            "species" => Self::Species,
            "character" => Self::Character,
            "copyright" => Self::Copyright,
            "meta" => Self::Meta,
            "lore" => Self::Lore,
            _ => return None,
        })
    }
}

/// One tag an e621 tagger found.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub name: String,
    pub kind: Kind,
    pub score: f32,
}

/// e621 names with another name on Danbooru.
const RENAMED: &[(&str, &str)] = &[
    ("anthro", "furry"),
    ("gynomorph", "futanari"),
    ("herm", "futanari"),
    ("maleherm", "male_futanari"),
    ("andromorph", "cuntboy"),
    ("zero_pictured", "no_humans"),
    ("pokemon_(species)", "pokemon_(creature)"),
    ("vulva", "pussy"),
    ("balls", "testicles"),
    ("butt", "ass"),
    ("big_breasts", "large_breasts"),
    ("areola", "areolae"),
    ("flat_colors", "flat_color"),
    ("traditional_media_(artwork)", "traditional_media"),
    ("watercolor_(artwork)", "watercolor_(medium)"),
    ("sketch_page", "sketch"),
];

/// e621 tags that say who is in the picture: they become count tags.
const CAST: &[&str] = &[
    "solo",
    "duo",
    "trio",
    "group",
    "male",
    "female",
    "intersex",
    "ambiguous_gender",
];

/// e621 tags left out: `nude` there is any unclothed character, a cartoon
/// cat too, which would make the post questionable here.
const DROPPED: &[&str] = &["nude"];

/// Species that say nothing about a drawing here: every person is human,
/// every furry a mammal.
const PLAIN_SPECIES: &[&str] = &["human", "humanoid", "mammal"];

/// e621 tags that say a picture has a furry or an animal in it.
const FURRY: &[&str] = &["anthro", "feral", "taur"];

/// Breast tags a Danbooru tagger puts on someone it took for a girl.
const BREASTS: &[&str] = &[
    "breasts",
    "small_breasts",
    "medium_breasts",
    "large_breasts",
    "huge_breasts",
    "gigantic_breasts",
    "flat_chest",
    "cleavage",
];

/// The Danbooru name of an e621 tag.
pub fn danbooru_name(name: &str) -> &str {
    RENAMED
        .iter()
        .find(|(from, _)| *from == name)
        .map_or(name, |(_, to)| to)
}

/// How a person of this e621 sex is counted on Danbooru: a futanari is a
/// girl, a cuntboy or a male futanari a boy.
fn counted_as(sex: &str) -> Option<FigureKind> {
    match sex {
        "female" | "gynomorph" | "herm" | "intersex" => Some(FigureKind::Girl),
        "male" | "andromorph" | "maleherm" | "femboy" => Some(FigureKind::Boy),
        "ambiguous_gender" | "ambiguous" => Some(FigureKind::Other),
        _ => None,
    }
}

/// Who is in the picture, when the tags say it exactly: one person of a
/// sex, a pair (`male/female`), or two or three of one sex.
pub fn cast(found: &[Found]) -> Option<Vec<FigureKind>> {
    let has = |name: &str| found.iter().any(|f| f.name == name);
    let mut sexes: Vec<FigureKind> = Vec::new();
    for f in found {
        // The most telling sex: `gynomorph` over the `intersex` it implies.
        if f.name == "intersex"
            && ["gynomorph", "herm", "andromorph", "maleherm"]
                .iter()
                .any(|s| has(s))
        {
            continue;
        }
        if let Some(kind) = counted_as(&f.name)
            && !sexes.contains(&kind)
        {
            sexes.push(kind);
        }
    }
    let pair = found.iter().find_map(|f| {
        let (a, b) = f.name.split_once('/')?;
        Some([counted_as(a)?, counted_as(b)?])
    });
    if has("solo") {
        return match sexes[..] {
            [one] => Some(vec![one]),
            _ => None,
        };
    }
    if has("duo") {
        return match (pair, &sexes[..]) {
            (Some(pair), _) => Some(pair.to_vec()),
            (None, [one]) => Some(vec![*one; 2]),
            (None, [a, b]) => Some(vec![*a, *b]),
            _ => None,
        };
    }
    if has("trio") {
        return match sexes[..] {
            [one] => Some(vec![one; 3]),
            _ => None,
        };
    }
    None
}

/// Who one person is by the body, after Danbooru's rule: breasts or a vulva
/// make a girl (a futanari with a penis too), a penis alone a boy. The
/// breasts are e621's, as the Danbooru tagger gives them to whoever it
/// took for a girl; genitals count from either.
fn by_body(found: &[Found], danbooru: &[FoundTag]) -> Option<FigureKind> {
    let e621 = |names: &[&str]| found.iter().any(|f| names.contains(&f.name.as_str()));
    let theirs = |names: &[&str]| danbooru.iter().any(|t| names.contains(&t.name.as_str()));
    let breasts = found
        .iter()
        .any(|f| f.name.ends_with("breasts") && f.name != "flat_breasts");
    let penis = e621(&["penis", "balls"]) || theirs(&["penis", "testicles"]);
    if breasts || e621(&["vulva"]) || theirs(&["pussy"]) {
        Some(FigureKind::Girl)
    } else if penis {
        Some(FigureKind::Boy)
    } else {
        None
    }
}

/// The pairing tags Danbooru uses, from e621's.
fn pairing(found: &[Found]) -> Vec<&'static str> {
    let mut out = Vec::new();
    for f in found {
        let tag = match f.name.as_str() {
            "male/female" => "hetero",
            "male/male" => "yaoi",
            "female/female" => "yuri",
            _ => continue,
        };
        if !out.contains(&tag) {
            out.push(tag);
        }
    }
    out
}

/// What an e621 tagger found, with the tags implied by another one left out
/// (`canine` under `domestic_dog`): the post keeps the most telling.
fn most_specific<'a>(found: &'a [Found], implies: &HashMap<String, Vec<String>>) -> Vec<&'a Found> {
    let mut implied: HashSet<String> = HashSet::new();
    for f in found {
        let mut todo: Vec<&str> = implies
            .get(&f.name)
            .map(|v| v.iter().map(String::as_str).collect())
            .unwrap_or_default();
        while let Some(next) = todo.pop() {
            if implied.insert(next.to_owned())
                && let Some(more) = implies.get(next)
            {
                todo.extend(more.iter().map(String::as_str));
            }
        }
    }
    found
        .iter()
        .filter(|f| {
            // Only species run deep; a general tag and what it implies are
            // both said on Danbooru (`humanoid_penis`, `penis`), and so is
            // `pokemon_(creature)` with the Pokémon.
            f.kind != Kind::Species || f.name == "pokemon_(species)" || !implied.contains(&f.name)
        })
        .collect()
}

/// The category a tag gets here. A Pokémon is a character on Danbooru.
fn category(f: &Found, implies: &HashMap<String, Vec<String>>) -> Option<TagCategory> {
    match f.kind {
        Kind::Character => Some(TagCategory::Character),
        Kind::Copyright => Some(TagCategory::Copyright),
        // Its meta tags are Danbooru's general ones: `comic`, `monochrome`.
        Kind::Species
            if implies
                .get(&f.name)
                .is_some_and(|v| v.iter().any(|i| i == "pokemon_(species)")) =>
        {
            Some(TagCategory::Character)
        }
        _ => None,
    }
}

/// The rating an e621 tagger gives. e621's safe is Danbooru's general and
/// sensitive both: the tags raise it where they call for more.
fn rating(found: &[Found]) -> Option<Rating> {
    found
        .iter()
        .filter(|f| f.kind == Kind::Meta)
        .filter_map(|f| match f.name.as_str() {
            "safe" => Some((f.score, Rating::Safe)),
            "questionable" => Some((f.score, Rating::Questionable)),
            "explicit" => Some((f.score, Rating::Explicit)),
            _ => None,
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, r)| r)
}

/// Whether a tag is only there to say who is in the picture, or rate it,
/// or isn't kept.
fn structural(f: &Found) -> bool {
    CAST.contains(&f.name.as_str())
        || DROPPED.contains(&f.name.as_str())
        || f.name.contains('/')
        || f.kind == Kind::Lore
        || (f.kind == Kind::Meta && ["safe", "questionable", "explicit"].contains(&f.name.as_str()))
}

/// Whether a tag would make the post questionable or explicit when the
/// e621 tagger itself rates the picture safe: there `topless` is a male
/// cartoon animal without a shirt.
fn too_strong(name: &str, found: &[Found]) -> bool {
    let adult = rating(found).is_some_and(|r| r.to_db() >= Rating::Questionable.to_db());
    !adult && floor([name]).is_some_and(|r| r.to_db() >= Rating::Questionable.to_db())
}

/// The furry tags for who is in the picture, by sex.
fn furry_of(cast: &[FigureKind]) -> Vec<&'static str> {
    let mut out = Vec::new();
    if cast.contains(&FigureKind::Boy) {
        out.push("furry_male");
    }
    if cast.contains(&FigureKind::Girl) {
        out.push("furry_female");
    }
    out
}

fn push(out: &mut Vec<FoundTag>, name: &str, category: Option<TagCategory>, score: f32) {
    if !out.iter().any(|t| t.name == name) {
        out.push(FoundTag {
            name: name.to_owned(),
            category,
            score,
        });
    }
}

/// An e621 tagger's answer on its own, in Danbooru names where they differ:
/// count tags when the picture says them exactly, the most telling species,
/// and its rating.
pub fn alone(
    found: &[Found],
    implies: &HashMap<String, Vec<String>>,
) -> (Vec<FoundTag>, Option<Rating>) {
    let mut out = Vec::new();
    let cast = cast(found);
    if let Some(cast) = &cast {
        for tag in count_tags(cast) {
            push(&mut out, &tag, None, 1.0);
        }
    }
    for tag in pairing(found) {
        push(&mut out, tag, None, 1.0);
    }
    let furry = found.iter().any(|f| f.name == "anthro");
    for f in most_specific(found, implies) {
        let name = danbooru_name(&f.name);
        if structural(f) || too_strong(name, found) {
            continue;
        }
        push(&mut out, name, category(f, implies), f.score);
    }
    if furry && let Some(cast) = &cast {
        for tag in furry_of(cast) {
            push(&mut out, tag, None, 1.0);
        }
    }
    (out, rating(found))
}

/// A Danbooru tagger's answer with an e621 tagger's. The e621 count wins
/// when the Danbooru tagger gave none, or when one person is in the picture
/// and the body agrees with e621 ([`by_body`]). Its characters and series
/// are added, its species on furry art and Pokémon, and its other tags
/// whose names the Danbooru tagger also knows (`known`).
pub fn merge(
    danbooru: (Vec<FoundTag>, Option<Rating>),
    found: &[Found],
    implies: &HashMap<String, Vec<String>>,
    known: impl Fn(&str) -> bool,
) -> (Vec<FoundTag>, Option<Rating>) {
    let (mut tags, danbooru_rating) = danbooru;
    let furry = found.iter().any(|f| FURRY.contains(&f.name.as_str()));
    if let Some(cast) = cast(found) {
        let theirs: Vec<FigureKind> = tags.iter().flat_map(|t| kinds_of(&t.name)).collect();
        // With no count of its own, it must have seen someone: e621's
        // taggers see a furry in a still life.
        let seen = tags
            .iter()
            .any(|t| t.name == "solo" || t.name.starts_with("multiple_"));
        let settled = (theirs.is_empty() && seen)
            || (!same_people(&theirs, &cast)
                && matches!((&cast[..], by_body(found, &tags)), ([one], Some(body)) if *one == body));
        if settled {
            tags.retain(|t| !is_count_tag(&t.name));
            for tag in count_tags(&cast).iter().rev() {
                tags.insert(
                    0,
                    FoundTag {
                        name: tag.clone(),
                        category: None,
                        score: 1.0,
                    },
                );
            }
            let has_breasts = found.iter().any(|f| f.name.ends_with("breasts"));
            if !cast.contains(&FigureKind::Girl) && !has_breasts {
                tags.retain(|t| !BREASTS.contains(&t.name.as_str()));
            }
            // `furry_female` on a male, say.
            if tags.iter().any(|t| t.name.starts_with("furry_")) {
                tags.retain(|t| !t.name.starts_with("furry_"));
                for tag in furry_of(&cast) {
                    push(&mut tags, tag, None, 1.0);
                }
            }
        }
    }
    for tag in pairing(found) {
        push(&mut tags, tag, None, 1.0);
    }
    for f in most_specific(found, implies) {
        let name = danbooru_name(&f.name);
        if structural(f) || too_strong(name, found) {
            continue;
        }
        let pokemon =
            category(f, implies) == Some(TagCategory::Character) && f.kind == Kind::Species;
        let wanted = match f.kind {
            Kind::Character | Kind::Copyright => true,
            // A species for a furry or an animal, and every Pokémon.
            Kind::Species => !PLAIN_SPECIES.contains(&name) && (furry || pokemon || known(name)),
            _ => known(name),
        };
        if wanted {
            push(&mut tags, name, category(f, implies), f.score);
        }
    }
    let rating = [danbooru_rating, rating(found)]
        .into_iter()
        .flatten()
        .max_by_key(|r| r.to_db());
    (tags, rating)
}

/// The people a Danbooru count tag stands for, when it says exactly.
fn kinds_of(tag: &str) -> Vec<FigureKind> {
    for kind in FigureKind::ALL {
        let one = kind.as_str();
        if tag == format!("1{one}") {
            return vec![kind];
        }
        for n in 2..=5 {
            if tag == format!("{n}{one}s") {
                return vec![kind; n];
            }
        }
    }
    Vec::new()
}

/// Whether two casts hold the same people, in any order.
fn same_people(a: &[FigureKind], b: &[FigureKind]) -> bool {
    let count = |v: &[FigureKind], k| v.iter().filter(|x| **x == k).count();
    FigureKind::ALL
        .into_iter()
        .all(|k| count(a, k) == count(b, k))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(names: &[&str]) -> Vec<Found> {
        names
            .iter()
            .map(|n| {
                let (name, kind) = match n.split_once('@') {
                    Some((name, kind)) => (name, Kind::parse(kind).unwrap()),
                    None => (*n, Kind::General),
                };
                Found {
                    name: name.to_owned(),
                    kind,
                    score: 0.9,
                }
            })
            .collect()
    }

    fn d(names: &[&str]) -> Vec<FoundTag> {
        names
            .iter()
            .map(|n| FoundTag {
                name: (*n).to_owned(),
                category: None,
                score: 0.9,
            })
            .collect()
    }

    fn implies() -> HashMap<String, Vec<String>> {
        [
            ("kirlia", "pokemon_(species)"),
            ("domestic_dog", "canis"),
            ("canis", "canine"),
            ("canine", "mammal"),
            ("gynomorph", "intersex"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_owned(), vec![b.to_owned()]))
        .collect()
    }

    fn names(tags: &[FoundTag]) -> Vec<&str> {
        tags.iter().map(|t| t.name.as_str()).collect()
    }

    #[test]
    fn who_is_there_when_the_tags_say_it_exactly() {
        use FigureKind::{Boy, Girl, Other};
        assert_eq!(cast(&e(&["solo", "male"])), Some(vec![Boy]));
        assert_eq!(
            cast(&e(&["solo", "gynomorph", "intersex"])),
            Some(vec![Girl])
        );
        assert_eq!(cast(&e(&["solo", "ambiguous_gender"])), Some(vec![Other]));
        assert_eq!(
            cast(&e(&["duo", "male", "female", "male/female"])),
            Some(vec![Boy, Girl])
        );
        assert_eq!(cast(&e(&["duo", "female"])), Some(vec![Girl, Girl]));
        assert_eq!(cast(&e(&["trio", "male"])), Some(vec![Boy; 3]));
        // Not said exactly: left to the Danbooru tagger.
        assert_eq!(cast(&e(&["solo", "male", "female"])), None);
        assert_eq!(cast(&e(&["group", "female"])), None);
        assert_eq!(cast(&e(&["trio", "male", "female"])), None);
        assert_eq!(cast(&e(&["male"])), None);
    }

    /// The owner's case: a male Kirlia drawn with a girl's face.
    #[test]
    fn a_male_with_a_girls_face_is_a_boy() {
        let wd = d(&[
            "1girl",
            "solo",
            "breasts",
            "small_breasts",
            "penis",
            "nipples",
            "kirlia",
            "smile",
        ]);
        let hydra = e(&[
            "solo",
            "male",
            "penis",
            "kirlia@species",
            "pokemon_(species)@species",
            "explicit@meta",
            "smile",
        ]);
        let (tags, rating) = merge((wd, Some(Rating::Questionable)), &hydra, &implies(), |_| {
            true
        });
        let names = names(&tags);
        assert_eq!(&names[..2], ["1boy", "solo"]);
        for gone in ["1girl", "breasts", "small_breasts"] {
            assert!(!names.contains(&gone), "{names:?}");
        }
        for kept in ["penis", "nipples", "kirlia", "smile", "pokemon_(creature)"] {
            assert!(names.contains(&kept), "{names:?}");
        }
        assert_eq!(rating, Some(Rating::Explicit));
        // A Pokémon is a character on Danbooru.
        let kirlia = tags.iter().filter(|t| t.name == "kirlia").count();
        assert_eq!(kirlia, 1);
    }

    #[test]
    fn a_futanari_stays_a_girl_and_is_named() {
        let wd = d(&["1girl", "solo", "breasts", "penis"]);
        let hydra = e(&["solo", "gynomorph", "intersex", "breasts", "penis"]);
        let (tags, _) = merge((wd, None), &hydra, &implies(), |_| true);
        let names = names(&tags);
        assert!(
            names.contains(&"1girl") && names.contains(&"breasts"),
            "{names:?}"
        );
        assert!(names.contains(&"futanari"), "{names:?}");
        assert!(
            !names.contains(&"1boy") && !names.contains(&"gynomorph"),
            "{names:?}"
        );
    }

    #[test]
    fn agreeing_counts_and_vague_ones_are_left_alone() {
        let wd = d(&["2girls", "multiple_girls", "yuri"]);
        let (tags, _) = merge(
            (wd.clone(), None),
            &e(&["duo", "female", "female/female"]),
            &implies(),
            |_| true,
        );
        assert_eq!(names(&tags), ["2girls", "multiple_girls", "yuri"]);
        let (tags, _) = merge(
            (wd, None),
            &e(&["group", "female", "male"]),
            &implies(),
            |_| true,
        );
        assert_eq!(names(&tags), ["2girls", "multiple_girls", "yuri"]);
    }

    #[test]
    fn only_names_the_danbooru_tagger_knows_are_added_besides_species_and_characters() {
        let hydra = e(&[
            "solo",
            "female",
            "anthro",
            "fur",
            "pawpads",
            "domestic_dog@species",
            "canis@species",
            "canine@species",
            "mammal@species",
            "some_one@character",
            "digital_media_(artwork)@meta",
        ]);
        let known = |n: &str| ["furry", "pawpads", "1girl", "solo"].contains(&n);
        let (tags, _) = merge(
            (d(&["1girl", "solo", "furry_female"]), None),
            &hydra,
            &implies(),
            known,
        );
        assert_eq!(
            names(&tags),
            [
                "1girl",
                "solo",
                "furry_female",
                "furry",
                "pawpads",
                "domestic_dog",
                "some_one"
            ]
        );
    }

    #[test]
    fn alone_it_counts_names_and_rates() {
        let hydra = e(&[
            "duo",
            "male",
            "female",
            "male/female",
            "anthro",
            "balls",
            "domestic_dog@species",
            "canis@species",
            "kirlia@species",
            "pokemon_(species)@species",
            "questionable@meta",
            "male_(lore)@lore",
        ]);
        let (tags, rating) = alone(&hydra, &implies());
        let names = names(&tags);
        assert_eq!(
            names,
            [
                "1girl",
                "1boy",
                "hetero",
                "furry",
                "testicles",
                "domestic_dog",
                "kirlia",
                "pokemon_(creature)",
                "furry_male",
                "furry_female"
            ]
        );
        assert_eq!(rating, Some(Rating::Questionable));
        let kirlia = tags.iter().find(|t| t.name == "kirlia").unwrap();
        assert_eq!(kirlia.category, Some(TagCategory::Character));
    }

    /// Hydra called some drawn girls male: without a body to say so, the
    /// Danbooru tagger's count stays.
    #[test]
    fn a_girl_e621_calls_male_stays_a_girl() {
        let wd = d(&["1girl", "solo", "long_hair", "small_breasts"]);
        let hydra = e(&["solo", "male", "long_hair", "human@species"]);
        let (tags, _) = merge((wd, None), &hydra, &implies(), |_| true);
        assert_eq!(
            names(&tags),
            ["1girl", "solo", "long_hair", "small_breasts"]
        );
    }

    #[test]
    fn without_a_count_of_its_own_the_e621_one_is_taken() {
        let wd = d(&["multiple_others", "smile"]);
        let hydra = e(&[
            "duo",
            "male",
            "female",
            "male/female",
            "feral",
            "domestic_cat@species",
        ]);
        let (tags, _) = merge((wd, None), &hydra, &implies(), |_| false);
        assert_eq!(
            names(&tags),
            ["1girl", "1boy", "smile", "hetero", "domestic_cat"]
        );
        // Nobody seen: a furry e621's tagger finds in a still life isn't.
        let still = d(&["no_humans", "shadow"]);
        let hydra = e(&["solo", "ambiguous_gender", "anthro", "mammal@species"]);
        let (tags, _) = merge((still, None), &hydra, &implies(), |_| true);
        assert_eq!(names(&tags), ["no_humans", "shadow", "furry"]);
    }

    #[test]
    fn a_safe_picture_gets_no_tag_that_would_make_it_adult() {
        let wd = d(&["1boy", "solo"]);
        let hydra = e(&["solo", "male", "topless", "anthro", "safe@meta"]);
        let (tags, rating) = merge((wd.clone(), Some(Rating::Safe)), &hydra, &implies(), |_| {
            true
        });
        assert!(!names(&tags).contains(&"topless"), "{:?}", names(&tags));
        assert_eq!(rating, Some(Rating::Safe));
        let (alone_tags, _) = alone(&hydra, &implies());
        assert!(!names(&alone_tags).contains(&"topless"));
        // Rated adult, it says what it sees.
        let hydra = e(&["solo", "male", "topless", "balls", "explicit@meta"]);
        let (tags, _) = merge((wd, None), &hydra, &implies(), |_| true);
        assert!(names(&tags).contains(&"topless") && names(&tags).contains(&"testicles"));
    }

    #[test]
    fn plain_people_get_no_species_and_cartoons_are_not_nude() {
        let wd = d(&["1girl", "solo"]);
        let hydra = e(&[
            "solo",
            "female",
            "nude",
            "human@species",
            "cat_humanoid@species",
            "comic@meta",
            "some_show@copyright",
        ]);
        let (tags, _) = merge((wd, None), &hydra, &implies(), |n| {
            n == "comic" || n == "nude"
        });
        assert_eq!(names(&tags), ["1girl", "solo", "comic", "some_show"]);
        // e621's meta tags are general here; its series stay series.
        let of = |n: &str| tags.iter().find(|t| t.name == n).and_then(|t| t.category);
        assert_eq!(of("comic"), None);
        assert_eq!(of("some_show"), Some(TagCategory::Copyright));
        let (alone, _) = alone(&hydra, &implies());
        assert!(!names(&alone).contains(&"nude"));
    }

    #[test]
    fn renamed_tags_are_valid_names_here() {
        for (from, to) in RENAMED {
            assert_eq!(crate::tag::normalize_tag(from).as_deref(), Ok(*from));
            assert_eq!(crate::tag::normalize_tag(to).as_deref(), Ok(*to));
        }
    }
}
