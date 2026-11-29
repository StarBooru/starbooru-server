//! The least rating a post's tags call for, after Danbooru's rules: shown
//! genitals and sex are explicit, nudity is questionable, underwear and the
//! like are sensitive. Danbooru's names, and e621's where they differ, as
//! taggers trained on either give them.

use crate::model::Rating;

const EXPLICIT: &[&str] = &[
    "penis",
    "pussy",
    "testicles",
    "balls",
    "anus",
    "clitoris",
    "erection",
    "genitals",
    "animal_genitalia",
    "knot",
    "sex",
    "vaginal",
    "anal",
    "oral",
    "fellatio",
    "cunnilingus",
    "irrumatio",
    "deepthroat",
    "paizuri",
    "titjob",
    "handjob",
    "footjob",
    "masturbation",
    "fingering",
    "penetration",
    "vaginal_penetration",
    "anal_penetration",
    "cum",
    "cum_in_pussy",
    "cum_in_ass",
    "cum_on_body",
    "cumdrip",
    "ejaculation",
    "pussy_juice",
    "precum",
    "after_sex",
    "group_sex",
    "threesome",
    "rape",
    "tentacle_sex",
    "sex_toy",
    "dildo",
    "presenting_pussy",
    "presenting_anus",
    "spread_pussy",
    "spread_anus",
    // Censoring is of genitals.
    "censored",
    "uncensored",
    "mosaic_censoring",
    "bar_censor",
];

const QUESTIONABLE: &[&str] = &[
    "nipples",
    "areolae",
    "areola_slip",
    "nipple_slip",
    "nude",
    "completely_nude",
    "topless",
    "bottomless",
    "breasts_out",
    "pubic_hair",
    "cameltoe",
    "groping",
    "breast_grab",
    "ass_grab",
    "convenient_censoring",
    "naked_apron",
];

const SENSITIVE: &[&str] = &[
    "cleavage",
    "underwear",
    "panties",
    "bra",
    "lingerie",
    "thong",
    "pantyshot",
    "upskirt",
    "downblouse",
    "underboob",
    "sideboob",
    "bikini",
    "micro_bikini",
    "covered_nipples",
    "bulge",
    "ass_focus",
];

/// The least rating `tags` call for, `None` when they call for none.
pub fn floor<'a>(tags: impl IntoIterator<Item = &'a str>) -> Option<Rating> {
    tags.into_iter()
        .filter_map(|tag| {
            if EXPLICIT.contains(&tag) {
                Some(Rating::Explicit)
            } else if QUESTIONABLE.contains(&tag) {
                Some(Rating::Questionable)
            } else if SENSITIVE.contains(&tag) {
                Some(Rating::Sensitive)
            } else {
                None
            }
        })
        .max_by_key(|r| r.to_db())
}

/// The rating for a post the AI tagged: the model's, raised to what the
/// post's tags call for. `None` when neither says anything.
pub fn ai_rating<'a>(
    model: Option<Rating>,
    tags: impl IntoIterator<Item = &'a str>,
) -> Option<Rating> {
    model
        .into_iter()
        .chain(floor(tags))
        .max_by_key(|r| r.to_db())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_strongest_tag_decides() {
        assert_eq!(floor(["1girl", "smile"]), None);
        assert_eq!(floor(["cleavage", "smile"]), Some(Rating::Sensitive));
        assert_eq!(floor(["cleavage", "nipples"]), Some(Rating::Questionable));
        assert_eq!(floor(["nude", "penis", "bra"]), Some(Rating::Explicit));
        // e621's names.
        assert_eq!(floor(["balls", "anthro"]), Some(Rating::Explicit));
    }

    #[test]
    fn the_tags_raise_the_models_rating_and_never_lower_it() {
        // The tags a tagger gave a nude male drawn with a girl's face.
        let tags = ["1girl", "completely_nude", "erection", "nipples", "solo"];
        assert_eq!(
            ai_rating(Some(Rating::Sensitive), tags),
            Some(Rating::Explicit)
        );
        assert_eq!(
            ai_rating(Some(Rating::Explicit), ["1girl"]),
            Some(Rating::Explicit)
        );
        assert_eq!(ai_rating(Some(Rating::Safe), ["1girl"]), Some(Rating::Safe));
        // A tagger with no rating of its own.
        assert_eq!(ai_rating(None, ["bikini"]), Some(Rating::Sensitive));
        assert_eq!(ai_rating(None, ["1girl"]), None);
    }

    #[test]
    fn the_lists_hold_tag_names_as_the_server_keeps_them() {
        for tag in EXPLICIT.iter().chain(QUESTIONABLE).chain(SENSITIVE) {
            assert_eq!(crate::tag::normalize_tag(tag).as_deref(), Ok(*tag));
        }
    }
}
