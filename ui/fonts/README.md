# UI fonts

The default presentation uses Inter Variable (Inter 4.1), an open-source
UI neo-grotesque with full Latin and Cyrillic coverage (248 Cyrillic glyphs in
U+0400..U+04FF) so English and Russian render in one consistent typeface with
identical weight ramp and metrics. The unmodified variable TTF files
`InterVariable.ttf` and `InterVariable-Italic.ttf` come from the official
[Inter](https://github.com/rsms/inter) 4.1 release (via nixpkgs' `inter` 4.1
package). They provide upright and italic faces with variable weights and
optical sizes, and are embedded by Slint. The original copyright and license
are preserved in [LICENSE-OFL-Inter.txt](LICENSE-OFL-Inter.txt), the SIL Open
Font License 1.1. Binary packages include the license and this provenance note
in `licenses/fonts/`.

The repository also retains DM Sans (`DMSans[opsz,wght].ttf`,
`DMSans-Italic[opsz,wght].ttf`, [LICENSE-OFL-DMSans.txt](LICENSE-OFL-DMSans.txt))
from [Google Fonts](https://github.com/google/fonts/tree/5b35b7208dd4100571326fdf37f030b32a524232/ofl/dmsans)
at commit `5b35b7208dd4100571326fdf37f030b32a524232` (not embedded by default
because it lacks Cyrillic glyphs).

No proprietary font files are bundled: Discord's gg sans and Windows' fonts aren't
here, and the display name fonts below are Discord's copies of fonts under the SIL
Open Font License. The earlier presentation mode retains Atkinson Hyperlegible Next and its metrics. DM Sans is an
alternative, not an exact reproduction of gg sans.

Atkinson Hyperlegible Next by the Braille Institute, the UI's typeface: the
static TTF styles Regular, Italic, Medium, Bold, Bold Italic and ExtraBold,
copied unmodified from the googlefonts/atkinson-hyperlegible-next repository at
commit 7925f50f649b3813257faf2f4c0b381011f434f1 (version 2.001, through
nixpkgs' `atkinson-hyperlegible-next`) on 2026-10-07. They're embedded in the
Yapfast binary by the Slint compiler. `LICENSE-OFL.txt` is their SIL Open Font
License 1.1, which permits embedding, modifying and redistributing them,
including in a public repository.

Satoshi by Indian Type Foundry was the second choice. Its ITF Free Font License
2.0 forbids redistributing the files through a public repository, so they
aren't here. To try it, download the static TTF styles Regular, Italic, Medium,
Bold, Bold Italic and Black from Fontshare
(https://www.fontshare.com/fonts/satoshi) into this folder, and follow the
comment at the top of `ui/yapfast.slint`.

## System24 font

System24 embeds DM Mono Light, Regular, Medium and Italic from
[Google Fonts](https://github.com/google/fonts/tree/main/ofl/dmmono) (upstream
[DM Mono](https://github.com/googlefonts/dm-mono/tree/57fadabfb200a77de2812540026c249dc3013077)).
These faces retain the original DM Mono outlines and advances for Latin.
Their Cyrillic outlines come from the corresponding
[JetBrains Mono](https://github.com/JetBrains/JetBrainsMono/tree/19371302b95d218af43299bce79ddbddd0bc364d)
faces, scaled to the 700-unit cap height and centered on the 600-unit advance.
The lowercase body is aligned to DM Mono's 496-unit x-height while keeping
ascenders, descenders and accents. Cyrillic weights are matched to DM Mono's
Latin stem widths (`Regular` uses the lighter Cyrillic cut and `Medium` uses
the regular cut) with horizontal width capped to keep sidebearings open inside
the 600-unit advance cell. The bundled Bold (700) uses emboldened Medium
outlines for both scripts with the same family name, advances, and capped
sidebearings. All five faces omit TrueType grid-fitting instructions so
Skia rasterizes the two scripts consistently at small sizes.
[DM Mono](LICENSE-OFL-DMMono.txt) and [JetBrains Mono](LICENSE-OFL-JetBrainsMono.txt)
are both under the SIL Open Font License 1.1.

The system24 panel legends use Yapfast Legend Mono Medium, an ASCII subset of
the bundled DM Mono Medium with grid-fitting instructions removed. This keeps
the outlines and advance widths while allowing grayscale antialiasing at 15px.

## Display name fonts

`DisplayName-*` are the fonts Discord's client draws display name styles
in, all eleven. Nine are Sakura (Cherry Bomb One), Jellybean (Chicle),
Modern (MuseoModerno), 8Bit (Pixelify Sans), Tempo (Zilla Slab), Monkey Bars
(Playpen Sans), Mainframe (Orbitron), Headbang (New Rocker) and Journal
(Kalam). Each is a Google Fonts family licensed
under the SIL Open Font License 1.1. The files are Discord's own copies, from
the `@font-face` rules of its web client's stylesheet
(`https://discord.com/assets/<hash>.woff2`), whose name tables carry the
copyright lines in [LICENSE-OFL-DisplayNames.txt](LICENSE-OFL-DisplayNames.txt)
and link the OFL; Discord renamed those whose licence reserves their name
(Chicle, Orbitron, New Rocker) and subset them to Latin. They were converted
from WOFF2 to TrueType here, and Tempo, Monkey Bars, Headbang and Journal
subset further to Basic Latin, Latin-1, Latin Extended-A and common
punctuation, which keeps them to 40 to 100 KB each (Monkey Bars, 180 KB). A
name outside that range falls back to the usual font, as it does in Discord's
client. They are embedded in the binary by Slint.

The other two come from their designers' releases, not Discord's copies, and
keep their own family names:

- Medieval is Max Lillo's Néo-castel, `DisplayName-Medieval.otf` (17,064
  bytes). It is the WOFF2 `resources/fonts/Neo-castel/webfont/Neo-castel.woff2`
  of [zine_studio](https://hunterirving.com/git/zine_studio) (SHA-256
  `d4b4484ded262cbccd93eb6aa23e50253ac8695cbb3e4dc116cb92d6a3d84a1d`),
  unwrapped to OpenType with fontTools: a change of format only, its CFF
  outlines, glyphs and name table as they were, which is why it is an `.otf`
  and not a TrueType file. Its licence, the `Licence.txt` beside it there, is
  unchanged in [LICENSE-OIFL-Medieval.txt](LICENSE-OIFL-Medieval.txt): the
  OIFL, Max Lillo's French inclusive-language text of the SIL Open Font
  License 1.1, "Copyright (c) 2023 Max Lillo", whose Reserved Font Name is
  Ébullition, not Néo-castel. The family is "Néo-castel", drawn at 400 as
  Discord's client does. It has no `^` or `~`.
- Vampyre is Sinistre by Jules Durand and Collletttivo,
  `DisplayName-Vampyre.ttf` (67,616 bytes). It is a static cut of
  `fonts/SinistreVF.ttf` from
  [collletttivo/sinistre](https://github.com/collletttivo/sinistre) at commit
  `fbf85f1130670ff2e1b944a17ec13872996b4305`, made with fontTools at weight
  548 (between upstream's Regular, 400, and Bold, 673), where the outlines and
  advances of Discord's Vampyre match it best, and subset to the same Latin
  ranges as above; the upstream static Regular is 191 KB and lighter than
  Discord draws it. Its licence, upstream's `LICENSE.txt`, is unchanged in
  [LICENSE-OFL-Vampyre.txt](LICENSE-OFL-Vampyre.txt): the SIL Open Font
  License 1.1, "Copyright © 2023, Collletttivo". It reserves no font name,
  so the modified cut keeps the family name "Sinistre", at weight 548.

A name styled in a script one of these lacks shows in the usual font. Binary
packages include these licences and notes in `licenses/fonts/`.
