//! D-1201: a speaker's display name is chosen by that person, and it is shown next to the
//! `|owner` mark (`[uN|name|owner]`). A name that reads as the mark must not be shown.

const OWNER_MARK: &[u8] = b"owner";

/// Characters that end a label field or look like they do: vertical bars and square brackets.
const FIELD_SEPARATORS: &[char] = &[
    '|', '｜', '¦', '￤', '￨', 'ǀ', 'ǁ', '‖', '∣', '∥', '⎜', '⎟', '⎢', '⎥', '⎪', '⎸', '⎹', '⏐',
    '│', '┃', '┆', '┇', '┊', '┋', '║', '╎', '╏', '╽', '╿', '▏', '▕', '❘', '❙', '❚', '⼁', '〡',
    '︱', '︳', '丨', '［', '］', '[', ']',
];

/// Characters that look like a letter of [`OWNER_MARK`], accented Latin letters included.
/// Full-width, circled and mathematical letters are computed in [`ascii_of_styled`] instead.
const LOOKALIKES: &[(char, &str)] = &[
    (
        'o',
        "\
         ºÒÓÔÕÖØòóôõöøŌōŎŏŐőƟƠơǑǒǪǫǬǭǾǿȌȍȎȏȪȫȬȭȮȯȰȱɵΌΘΟθοσόϑϴОоѲѳӦӧӨө\
         ӪӫՕօ\u{5e1}\u{647}\u{665}۵০੦૦௦౦೦൦๐໐၀ჿᄋᎾᏫᲿᴏᴑᴼᵒᶱᶿṌṍṎṏṐṑṒṓỌọỎỏỐ\
         ốỒồỔổỖỗỘộỚớỜờỞởỠỡỢợὀὁὂὃὄὅὈὉὊὋὌὍὸόῸΌ⁰₀ₒℴ⓪○◯⚪⭕ⱺⲞⲟⵔ〇ㅇ㉧ꓳꮎꮻﾷ￮𐐄𐐬𐞢𜳰\
         𞀼𞁎𞁜🯰",
    ),
    (
        'w',
        "\
         ŴŵƜɯʍʷΏΩωώШЩшщѠѡԜԝԱաพฬᎳᗯᴡᵂᵚẀẁẂẃẄẅẆẇẈẉẘὠὡὢὣὤὥὦὧὨὩὪὫὬὭὮὯὼώᾠᾡᾢᾣ\
         ᾤᾥᾦᾧᾨᾩᾪᾫᾬᾭᾮᾯῲῳῴῶῷῺΏῼ₩ΩⱲⱳⲰⲱꓪꞶꞷꭩꮃ￦𞁆𞁤",
    ),
    (
        'n',
        "\
         ÑñŃńŅņŇňŊŋƝƞǸǹȠɲɳɴΉΗΝΠήηπϖЍИЙПийпѝӢӣӤӥՈՌոռᑎᴎᴺᵑᵰᶇᶮᶯᶰṄṅṆṇṈṉṊṋἠ\
         ἡἢἣἤἥἦἧἨἩἪἫἬἭἮἯὴήᾐᾑᾒᾓᾔᾕᾖᾗᾘᾙᾚᾛᾜᾝᾞᾟῂῃῄῆῇῊΉῌⁿₙ₦ℕℼℿⲚⲛꓠꞐꞑ𞀸𞀽𞁙𞁝",
    ),
    (
        'e',
        "\
         ÈÉÊËèéêëĒēĔĕĖėĘęĚěƎƏƐǝȄȅȆȇȨȩɆɇɘəɛΈΕΞΣέεξϵϹЀЁЄЕЭеэѐёєҼҽҾҿӖӗӬӭ\
         ᎬᴇᴱᴲᵉᵊᵋᶒḔḕḖḗḘḙḚḛḜḝẸẹẺẻẼẽẾếỀềỂểỄễỆệἐἑἒἓἔἕἘἙἚἛἜἝὲέῈΈₑₔ€ℇ℮ℯℰⅇⱸⲈ\
         ⲉꓰꬲꭼ𐞎𞀵𞁈𞁖",
    ),
    (
        'r',
        "\
         ®ŔŕŖŗŘřƦȐȑȒȓɌɍɹɼɽɾʀʁʳʴʶΓЃГЯгяѓҐґҒғՐրᎡᏒᖇᴙᴦᴿᵣᵲᵳᶉṘṙṚṛṜṝṞṟℛℜℝℾⱤⲄ\
         ⲅꓣꞦꞧꭇꭈꭱꮢ𐞨𐞩𐞪𞀳𞁔𞁧🄬",
    ),
];

/// Whether `name`, or a part of it between [`FIELD_SEPARATORS`], reads as the owner mark.
pub(super) fn reads_as_owner_mark(name: &str) -> bool {
    name.split(FIELD_SEPARATORS).any(part_reads_as_owner_mark)
}

/// Matches the whole part against [`OWNER_MARK`]. A symbol that looks like a letter (`○`) may be
/// that letter or a decoration, so bit `n` of `matched` says "the first `n` letters can be read".
fn part_reads_as_owner_mark(part: &str) -> bool {
    let mut matched = 1u32;
    for c in part.chars().filter(|&c| !is_ignored_letter(c)) {
        let mut next = if c.is_alphanumeric() { 0 } else { matched };
        if let Some(letter) = mark_letter(c) {
            for (i, &expected) in OWNER_MARK.iter().enumerate() {
                if letter == char::from(expected) && matched & (1 << i) != 0 {
                    next |= 1 << (i + 1);
                }
            }
        }
        matched = next;
        if matched == 0 {
            return false;
        }
    }
    matched & (1 << OWNER_MARK.len()) != 0
}

/// Combining marks and invisible fillers that Unicode counts as letters. The other invisible
/// characters, marks, spaces and symbols are not alphanumeric.
fn is_ignored_letter(c: char) -> bool {
    matches!(
        c,
        '\u{300}'..='\u{36f}'
            | '\u{5b0}'..='\u{5c7}'
            | '\u{610}'..='\u{61a}'
            | '\u{64b}'..='\u{65f}'
            | '\u{670}'
            | '\u{6d6}'..='\u{6ed}'
            | '\u{e31}'
            | '\u{e34}'..='\u{e3a}'
            | '\u{e4d}'
            | '\u{1ab0}'..='\u{1aff}'
            | '\u{1dc0}'..='\u{1dff}'
            | '\u{2de0}'..='\u{2dff}'
            | '\u{a674}'..='\u{a67b}'
            | '\u{a69e}'..='\u{a69f}'
            | '\u{115f}'..='\u{1160}'
            | '\u{3164}'
            | '\u{ffa0}'
    )
}

/// The lowercase ASCII letter `c` is or looks like, if any. The digit zero is an `o`.
fn mark_letter(c: char) -> Option<char> {
    let c = ascii_of_styled(c);
    if c.is_ascii() {
        return match c.to_ascii_lowercase() {
            '0' => Some('o'),
            letter if letter.is_ascii_lowercase() => Some(letter),
            _ => None,
        };
    }
    LOOKALIKES
        .iter()
        .find(|(_, similar)| similar.contains(c))
        .map(|&(letter, _)| letter)
}

/// Undoes the full-width, enclosed and mathematical styles, which Unicode lays out in order.
fn ascii_of_styled(c: char) -> char {
    let code = u32::from(c);
    let letter = |index: u32| char::from(b'a' + (index % 26) as u8);
    match code {
        0xff01..=0xff5e => char::from((code - 0xff01) as u8 + b'!'),
        0x249c..=0x24e9 => letter(code - 0x249c),
        0x1ccd6..=0x1ccef => letter(code - 0x1ccd6),
        0x1d400..=0x1d6a3 => letter(code - 0x1d400),
        0x1d7ce..=0x1d7ff => char::from(b'0' + ((code - 0x1d7ce) % 10) as u8),
        0x1f110..=0x1f129 => letter(code - 0x1f110),
        0x1f130..=0x1f149 => letter(code - 0x1f130),
        0x1f150..=0x1f169 => letter(code - 0x1f150),
        0x1f170..=0x1f189 => letter(code - 0x1f170),
        0x1f1e6..=0x1f1ff => letter(code - 0x1f1e6),
        _ => c,
    }
}
