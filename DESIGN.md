---
name: deskstream
description: The Windows launcher for deskstream, a graphite and chalk instrument panel in a small tray window.
colors:
  bg: "#0a0a0a"
  field-surface: "#121212"
  card: "#171717"
  chip-neutral-surface: "#1f1f1f"
  muted: "#262626"
  border: "#282828"
  chip-neutral-border: "#333333"
  border-strong: "#3a3a3a"
  selected-border: "#525252"
  placeholder: "#808080"
  chip-neutral-text: "#8a8a8a"
  muted-fg: "#a3a3a3"
  focus: "#a3a3a3"
  primary: "#e5e5e5"
  fg: "#fafafa"
  primary-fg: "#171717"
  ok: "#4fbf86"
  ok-surface: "#0f2e1d"
  ok-border: "#1b4a31"
  warn: "#e8b54a"
  warn-surface: "#33260a"
  warn-border: "#5a4413"
  error: "#f0726b"
  error-surface: "#2d0d0b"
  error-border: "#6a1f1b"
typography:
  headline:
    fontFamily: "Inter, Segoe UI, sans-serif"
    fontSize: "16px"
    fontWeight: 600
  title:
    fontFamily: "Inter, Segoe UI, sans-serif"
    fontSize: "14px"
    fontWeight: 600
  body:
    fontFamily: "Inter, Segoe UI, sans-serif"
    fontSize: "14px"
    fontWeight: 400
  label:
    fontFamily: "Inter, Segoe UI, sans-serif"
    fontSize: "14px"
    fontWeight: 500
  caption:
    fontFamily: "Inter, Segoe UI, sans-serif"
    fontSize: "12px"
    fontWeight: 400
  status:
    fontFamily: "Inter, Segoe UI, sans-serif"
    fontSize: "11px"
    fontWeight: 600
    letterSpacing: "0.5px"
  reading:
    fontFamily: "JetBrains Mono, Consolas, monospace"
    fontSize: "18px"
    fontWeight: 600
  address:
    fontFamily: "JetBrains Mono, Consolas, monospace"
    fontSize: "12px"
    fontWeight: 400
  field-mono:
    fontFamily: "JetBrains Mono, Consolas, monospace"
    fontSize: "14px"
    fontWeight: 400
rounded:
  hairline: "1.5px"
  chip: "4px"
  control: "10px"
  ring: "12px"
  card: "14px"
spacing:
  "2": "2px"
  "4": "4px"
  "6": "6px"
  "8": "8px"
  "10": "10px"
  "12": "12px"
  "14": "14px"
  "16": "16px"
  "20": "20px"
  "32": "32px"
components:
  button-primary:
    backgroundColor: "{colors.primary}"
    textColor: "{colors.primary-fg}"
    typography: "{typography.label}"
    rounded: "{rounded.control}"
    padding: "0 14px"
    height: "32px"
  button-primary-hover:
    backgroundColor: "{colors.fg}"
  button-primary-disabled:
    backgroundColor: "{colors.muted}"
    textColor: "{colors.muted-fg}"
  button-secondary:
    backgroundColor: "transparent"
    textColor: "{colors.fg}"
    typography: "{typography.label}"
    rounded: "{rounded.control}"
    padding: "0 14px"
    height: "32px"
  button-secondary-hover:
    backgroundColor: "{colors.muted}"
  button-destructive:
    backgroundColor: "transparent"
    textColor: "{colors.error}"
    typography: "{typography.label}"
    rounded: "{rounded.control}"
    padding: "0 14px"
    height: "32px"
  icon-button:
    backgroundColor: "transparent"
    textColor: "{colors.muted-fg}"
    rounded: "{rounded.control}"
    size: "32px"
  icon-button-hover:
    backgroundColor: "{colors.muted}"
  chip-neutral:
    backgroundColor: "{colors.chip-neutral-surface}"
    textColor: "{colors.chip-neutral-text}"
    typography: "{typography.status}"
    rounded: "{rounded.chip}"
    padding: "0 8px"
    height: "20px"
  chip-ok:
    backgroundColor: "{colors.ok-surface}"
    textColor: "{colors.ok}"
    typography: "{typography.status}"
    rounded: "{rounded.chip}"
    padding: "0 8px"
    height: "20px"
  chip-warn:
    backgroundColor: "{colors.warn-surface}"
    textColor: "{colors.warn}"
    typography: "{typography.status}"
    rounded: "{rounded.chip}"
    padding: "0 8px"
    height: "20px"
  chip-error:
    backgroundColor: "{colors.error-surface}"
    textColor: "{colors.error}"
    typography: "{typography.status}"
    rounded: "{rounded.chip}"
    padding: "0 8px"
    height: "20px"
  host-card:
    backgroundColor: "{colors.card}"
    textColor: "{colors.fg}"
    typography: "{typography.title}"
    rounded: "{rounded.card}"
    padding: "12px 14px"
  field:
    backgroundColor: "{colors.field-surface}"
    textColor: "{colors.fg}"
    typography: "{typography.body}"
    rounded: "{rounded.control}"
    padding: "0 12px"
    height: "36px"
  notice:
    backgroundColor: "{colors.error-surface}"
    textColor: "{colors.error}"
    typography: "{typography.body}"
    rounded: "{rounded.control}"
    padding: "10px 10px 10px 12px"
  toggle-on:
    backgroundColor: "{colors.primary}"
    rounded: "{rounded.control}"
    width: "36px"
    height: "20px"
  toggle-off:
    backgroundColor: "{colors.muted}"
    rounded: "{rounded.control}"
    width: "36px"
    height: "20px"
---

# Design System: deskstream

This system describes the deskstream desktop app as built on Windows and macOS: the window in `crates/launcher/ui/launcher.slint` with its plain controls in `controls.slint`, the settings rows in `settings.slint`, the start flow and permissions cards in `setup.slint`, the custom title bar in `titlebar.slint`, the tray/menu bar icon and menu in `crates/launcher/ui/app.slint`, the card copy and states produced by `crates/launcher/src/rows.rs`, the host view model in `crates/launcher/src/host_ui.rs`, and the settings pages' rows and copy produced by `crates/launcher/src/pages.rs`. It is a native desktop app written in Slint and drawn by Slint's software renderer, not a web page. Color tokens live in the Slint `Theme` global; values listed here that are not in `Theme` are written inline in their component and are recorded because they render.

## Overview

**Creative North Star: "The Pocket Instrument Panel"**

A paired device is a live instrument, not a contact. Each card leads with the device's current round trip as a reading in large mono figures beside an eight-sample sparkline, so the list answers "which one is up, and how fast" before anything is clicked. The world is graphite and chalk: a near-black ground, graphite cards drawn with one-pixel hairlines, chalk text in two strengths, and three signal colors that each mean one thing. It is the same instrument-panel language as the developer's Plant Notice client, scaled down to a 540 by 860 tray window, in dark by default and in a light inversion when Windows or the person asks for it.

The launcher is small and quiet. One window with its own title bar, one list, one footer; settings and pairing are pages that replace the list behind a back arrow rather than dialogs or tabs. Motion is short and explains a change: a page slides in from the side it lies on, the reading rolls to each new value, the selected card opens downward, a choice's pill slides to the option chosen, hover and selection fade their colors, and the toggle knob slides. Only the loader turns continuously, and only while something is in progress. Surfaces are flat; depth is a step in gray, never a shadow.

The system refuses the default device list: icon tiles, status dots and a Connect button on every row. Each card names its machine's shape with a bare line icon, never a tile. Only the selected card opens its second line with Forget and the primary action, and only a reading or a status chip occupies the right side, never both.

**Key Characteristics:**
- Graphite and chalk on near-black, flat, with 1px hairlines doing all separation.
- The round trip is the headline of every answering card: JetBrains Mono, 18px, semibold, right-aligned in a fixed column, in the tone of its health.
- Three signal hues, each with a matched surface, border and text: green for a healthy reading, amber for in use, streaming or update, coral for refusals and failures.
- Statuses are small tracked capitals in outlined chips; everything else is sentence case.
- Progressive disclosure inside the card: selection reveals the second line; Forget confirms inline.
- Keyboard focus is shown after Tab only, never after a click, except in text fields.
- Two themes from one set of tokens: graphite and chalk, or its light inversion, following Windows unless Settings pick one.

## Colors

A monochrome graphite ramp carries the whole interface; color appears only as a signal about a device's state. The values here are the dark theme's; the light theme is listed after them.

### Primary
- **Chalk Key** (`primary`): the fill of the one primary button on screen (Connect, Take over, Pair again, Pair) and the track of a toggle that is on. On hover the primary button brightens to Chalk White. It is a near-white, not a hue: the strongest action is the lightest object.
- **Graphite Ink** (`primary-fg`): text on Chalk Key, and the knob of a toggle that is on. It equals the card fill, so the primary button reads as a hole punched through to chalk.

### Secondary
- **Reading Green** (`ok`): a healthy reading, a round trip under 15 ms. It colors the reading and strokes the sparkline, and colors the ONLINE chip, which shows only until the first round trip arrives. Its surface (`ok-surface`) and border (`ok-border`) dress that chip.

### Tertiary
- **Signal Amber** (`warn`): the device is busy or needs attention without anything being wrong: IN USE (streaming to another PC), STREAMING (streaming to this PC), UPDATE (protocol versions differ), and a reading from 15 ms up to 50 ms, which works but no longer feels local. Surface `warn-surface`, border `warn-border`.
- **Refusal Coral** (`error`): something refused or failed: NOT PAIRED, PROBLEM, the dismissable session notice and its dismiss cross, a pairing failure, a setting that was refused, the destructive Forget confirmation, and a reading of 50 ms or more, too slow to type on comfortably. Surface `error-surface`, border `error-border`. Coral text always sits on its own dark coral surface or on graphite.

### Neutral
- **Near-Black Ground** (`bg`): the window behind everything.
- **Inset Well** (`field-surface`): the inside of a text field, one step below the card so a field reads as recessed.
- **Graphite Card** (`card`): every host card.
- **Chip Slate** (`chip-neutral-surface`, `chip-neutral-border`, `chip-neutral-text`): the neutral chip for CHECKING, CONNECTING and OFFLINE. The text is dimmer than secondary text on purpose: a neutral status is information, not a call to act.
- **Muted Graphite** (`muted`): hover fill for secondary and icon buttons, the disabled button fill, the off toggle track, a choice's pill and an option's hover in an open select.
- **Hairline** (`border`): card borders at rest, the rule above the list's footer, the rule inside a selected card, the rule between settings.
- **Inset Well** also fills a choice's track, a select's box and a number field.
- **Strong Hairline** (`border-strong`): secondary button outlines, field outlines at rest, card borders on hover, the scroll thumb, and the app icon's tile edge.
- **Selected Hairline** (`selected-border`): the border of the selected card.
- **Placeholder Gray** (`placeholder`): example text in an empty field.
- **Chalk Dust** (`muted-fg`): secondary text: addresses, detail lines, the "ms" unit, footnotes, the last stream line, explanations, the version, icon strokes, and a card's machine icon until the card is selected.
- **Focus Gray** (`focus`): every keyboard focus indicator. It shares Chalk Dust's value but is its own token.
- **Chalk White** (`fg`): names, headings, labels, the selected card's machine icon, and the primary button's hover fill.

### Light theme
The light theme inverts the ramp rather than adding hues: a paper ground (`bg` #f5f5f4), white cards (`card` #ffffff), inset wells at #fafafa, hairlines from #e3e3e1 (`border`) through #cfcfcc (`border-strong`) to #8f8f8c (`selected-border`), graphite ink (`fg` #0a0a0a, `muted-fg` #575757), and a graphite Chalk Key (`primary` #1c1c1c with `primary-fg` #fafafa). The signal hues darken to keep 4.5:1 on white: `ok` #17784a, `warn` #8a5a00, `error` #b42f28, each on a pale matched surface and border. Every component takes its colors from the same `Theme` tokens, so nothing is drawn differently in light, only in other values. "Follow Windows" reads Windows' app theme and changes with it; the title bar follows the same choice.

### Named Rules
**The One Meaning Rule.** Green means a healthy reading, amber means in use or attention, coral means refused or failed. A reading takes the hue of its health by the same meaning: slow is attention, too slow is a failure of the link. A hue never decorates, and a state never borrows another state's hue. The app mark's shared green pixel is the one exception. It stays green regardless of device status.

**The Matched Triple Rule.** Every tone renders as a set of three: a dark surface, a border one step lighter, and text at full signal strength. Never put signal text on another tone's surface or signal color as a large fill.

**The Chalk Is The Accent Rule.** The primary action is the near-white Chalk Key, not a brand color. There is at most one primary button per view.

## Typography

**Body Font:** Inter (Regular 400, Medium 500, SemiBold 600, bundled in `assets/fonts/` under the OFL)
**Reading Font:** JetBrains Mono (Regular 400, SemiBold 600, bundled likewise)

**Character:** Inter carries every word at a calm 14px; JetBrains Mono carries every measurement and every address, so anything a person might compare digit by digit sits on a fixed grid. Both are embedded in the binary; the app never falls back to a system face. Line heights are the fonts' own metrics; the build sets none.

### Hierarchy
- **Headline** (Inter 600, 16px): the empty state's title.
- **Bar title** (Inter 600, 13px): the page's title in the title bar ("Pair a device", "Settings", a section's name, a device's name), cut short with an ellipsis when the window is narrow.
- **Wordmark** (Syne 700 at 18px, drawn as one Slint path in `wordmark.slint`): the app's name in the list page's title bar. `tools/wordmark.py` generates it from the font, so only the name's shapes ship, never the font; changing the name or the font is one run of the script. Its lowercase centres on the app mark, and it fades with the title when the window is inactive.
- **Title** (Inter 600, 14px): a device's name on its card (its nickname when it has one), elided when long.
- **Body** (Inter 400, 14px): the window default. Instructions, notices, empty-state text, wrapped to the window width.
- **Label** (Inter 500, 14px): button text, field labels, setting labels, section titles on the settings index.
- **Caption** (Inter 400, 12px): detail lines under a name, the selected card's "Last used" footnote and its own-settings line, the Forget confirmation, setting explanations, a section's summary on the index, the version line, a number field's unit, and the "ms" unit beside a reading.
- **Status** (Inter 600, 11px, 0.5px tracking, upper case): chip text only. The upper case comes from the copy (`to_uppercase` in `rows.rs`), not from a text transform.
- **Reading** (JetBrains Mono 600, 18px): the round trip, right-aligned in a 46px minimum column so every card's sparkline starts at the same x. Fixed-width figures keep its width steady while it rolls.
- **Address** (JetBrains Mono 400, 12px): a device's address when it is the detail line, and the last stream line ("HEVC 4:4:4 10-bit · 2560×1440 · 60 Hz") under "Last used".
- **Field Mono** (JetBrains Mono 400, 14px): the Address and PIN fields and their placeholders, and a number field's digits.

### Named Rules
**The Mono Means Measured Rule.** JetBrains Mono is for numbers and addresses only: readings, host addresses, stream formats, the address and PIN a person types. Names, statuses and sentences stay in Inter.

**The Capitals Are For Status Rule.** Tracked capitals appear only inside a status chip. Headings, buttons and labels are sentence case.

## Layout

A single column in a resizable native window: preferred 540 by 860, wide enough that a selected card's buttons sit beside its footnote and stream line and tall enough that the settings and macOS host pages fit without scrollbars, minimum 360 by 440. Widened, the pages keep to a centred column at most 640px wide, so cards never stretch across the screen. The window title, for the taskbar and Alt+Tab, is "deskstream".

- **Title bar** (40px, on `bg`, in place of Windows' own): the page's way back and title at left, the page's actions as 32px icon buttons at right, then minimise and close, each 46px wide and the bar's full height. The list page leads its title with the 20px app mark at 12px from the edge; other pages lead with the back chevron at 4px. Pages start 6px below the bar.
- **Host list**: a scrolling column with 12px side and bottom gutters and 8px between cards. When the list is taller than the window, a 3px thumb in `border-strong` appears 6px from the right edge; there is no track and no native scrollbar.
- **Footer** (56px, list page only): the version ("v0.1.0") at 16px from the left, under a full-width hairline rule while any device is paired. Each card shows its own status, so the footer does not count them.
- **Pages** (Pair a device, a settings section, a device's settings): 16px padding with no extra at the top, content aligned to the top, a purpose line in Chalk Dust first. Pair stacks with 16px gaps. Settings pages separate rows with 16px gaps and a hairline rule; a control sits in a 200px column at the right (a select fills it; a number field is a 76px box and its 32px unit), and a choice spans the row below its label. A page longer than the window scrolls with the same thumb as the list.
- **Settings index**: one line per section (title over its current values in a few words, a forward chevron at right) with 8px side padding, then at the bottom a 56px band with the version ("v0.1.0") at left and Open settings file at right.
- **Empty state**: centered vertically with 32px padding and 12px gaps: a 152 by 76 hairline tile on Graphite Card holding a laptop and a monitor (32px, 1.5px stroke, Chalk Dust) joined by five dashes in Selected Hairline, then the title and text, and the primary Pair a device button 8px further below.

Spacing is a tight set of small steps (2, 4, 6, 8, 10, 12, 14, 16, 20, 32px) chosen per relationship rather than a strict multiple: 8px between siblings of a kind, 10px between a setting's label and its choice, 12px for gutters and card internals, 16px for page margins and between settings.

### Named Rules
**The Replace, Don't Stack Rule.** Pairing and settings replace the list as full pages with a back arrow. The launcher has no dialogs, sheets or tabs; a select opens its options inline, pushing the rows below down.

## Elevation & Depth

Flat. There are no shadows, gradients, blurs or glass anywhere. Depth is tonal layering in steps of gray (ground `bg`, then inset `field-surface`, then `card`, then `chip-neutral-surface`, then `muted`) and every boundary is a 1px hairline. Interaction states change a border or a fill, never lift a surface.

### Named Rules
**The Hairline Not Shadow Rule.** A surface separates from another by one step of gray and a 1px border. If something needs to stand out more, its border steps lighter (`border` to `border-strong` to `selected-border`); it never gains a shadow.

## Shapes

Soft rectangles at three radii: chips at 4px (nearly square, like a stamped label), controls at 10px (buttons, icon buttons, fields, the notice, and the 20px-tall toggle track, which this makes a full pill), and cards at 14px. Focus rings sit outside their control at the control's radius plus 2px (12px). The toggle knob is a 14px circle. The scroll thumb is a 3px bar with 1.5px ends.

Icons are Lucide's (ISC, path data taken from the lucide-icons repository, rects, circles and lines converted to path commands), drawn by one `Icon` component keyed by the `Glyph` enum as stroked Slint paths, never font glyphs: a 24-unit viewbox, a stroke of 2 units with round caps and joins, at 16px (1.33px stroke) on buttons and icon buttons and 12px (1px) in chips. The machine icon on a card is 20px at a 1.5px stroke, and the empty state's pair 32px at 1.5px. Shapes Lucide lacks are drawn in its style: the all-in-one (its monitor with an iMac's chin) and the compact Mac (a low box with a slot and a light). The sparkline is a 1.5px stroke with round caps and joins in a 56 by 20 box.

The app icon (`crates/launcher/ui/icon.svg`) shows two offset chalk screen frames around one green pixel on a graphite tile. The drawing aligned to the 16px grid (`icon-small.svg`) thickens the frames and drops the tile border. The title bar's 20px `AppMark`, the window icon and the tray use this small drawing in both themes. The Mac menu bar uses its foreground alone as a monochrome template. The Windows executables and Mac bundles use the small drawing below 32px and the full drawing from 32px up.

## Motion

Every transition is short, eases out, and explains a change; none loops except the loader.

- **Page:** a page coming in fades in while sliding 12px over 180ms, from the right going deeper and from the left going back to the list.
- **Card:** a card fades in over 160ms when its device is paired or the list first fills. Forgetting removes it at once.
- **Reading:** rolls from the old value to the new over 400ms, and its tone color fades over 200ms, as does the sparkline's.
- **Status chip:** its surface, border and text cross-fade over 150ms when the state changes.
- **Selected card:** its second line, own-settings line included, opens downward over 160ms and closes over 120ms, clipped, holding its buttons until it has closed. A card that loses the selection stays open for Windows' double-click time first, so the cards below hold still between the two clicks of a double-click; the wait stays when animations are off. While it waits its buttons are inert, and a click on them selects the card again.
- **Hover and selection:** card borders and the machine icon fade over 120ms; button and icon-button fills over 100ms.
- **Toggle:** the knob slides and the track's color fades over 120ms.
- **Choice:** the pill slides to the option chosen over 140ms.
- **Select:** its options unroll over 160ms and roll up over 120ms, clipped.
- **Theme:** changes at once; the tokens are a global the window reads, which Slint does not animate.
- **Loader:** Lucide's loader-circle turns once a second in the CHECKING and CONNECTING chips and on the Pair button while pairing runs.
- **Reduced motion:** when Windows' Animation effects setting is off (read each time the window opens), every duration is zero and the loader stands still.

## Components

### Buttons
Restrained and solid; a label, led by a 16px icon in the label's color when the action has one.
- **Shape:** gently rounded (10px), 32px tall, sized to their label with 14px side padding (10px on the left when an icon leads, with 6px between icon and text).
- **Icons:** Connect a play arrow, Take over a swap arrow, Pair again and Pair a link (a turning loader while pairing runs), Pair a device a plus, Open settings file Lucide's external link, as it opens the file in another app. Cancel and the confirming Forget have none.
- **Primary:** Chalk Key fill, Graphite Ink label, no border. Used for Connect, Take over, Pair again, Pair and the empty state's Pair a device.
- **Secondary:** transparent with a 1px `border-strong` outline and Chalk White label. Used for Cancel and Open settings file.
- **Destructive:** the secondary shape with a coral outline (`error-border`) and coral label. Used only for confirming Forget.
- **Hover:** primary brightens to Chalk White; secondary and destructive fill with Muted Graphite, fading over 100ms. The cursor becomes a pointer.
- **Disabled:** Muted Graphite fill, Chalk Dust label, default cursor, not focusable. A disabled Connect stays visible so the card still says what it would do.
- **Focus:** a 2px Focus Gray ring 3px outside the button at 12px radius, shown only when focus arrived by Tab. Enter or Space activates.

### Icon Buttons
- **Style:** 32px square, transparent, a 16px icon in Chalk Dust (Refusal Coral for Dismiss, on its coral notice); Muted Graphite fill on hover.
- **Uses:** Back (chevron), the list's Pair a device (plus) and Settings (gear) in the title bar, Dismiss (cross, inside a notice), a selected card's Settings for this device (sliders) and Forget (trash), and a device's reset arrow beside a setting it overrides (undo, "Use the setting for every device"). Each carries an accessible label naming its action; the card's two carry a tooltip too ("Settings for this device", "Forget"), since an icon alone does not say it.
- **Focus:** a 2px Focus Gray ring 2px outside at 12px radius, Tab only.

### Status Chips
- **Style:** 20px tall, 4px radius, 1px border, Status type, a 12px glyph 4px before the word in the chip's text color. 8px padding each side, 6px on the left when a glyph leads. Each tone uses its matched surface, border and text.
- **States:** neutral for CHECKING and CONNECTING (a turning loader) and OFFLINE (wifi-off); ok for ONLINE (wifi); warn for IN USE and STREAMING (cast) and UPDATE (an up arrow); error for NOT PAIRED (a broken link) and PROBLEM (a warning triangle). `rows.rs` picks the glyph in the same match arm as the word and tone.
- **Placement:** right side of a card, vertically centered, only when there is no reading.

### Host Card (signature component)
The instrument. One per paired device.
- **Corner Style:** 14px.
- **Background:** Graphite Card with a 1px border: `border` at rest, `border-strong` on hover, `selected-border` when selected, `focus` when focused by Tab.
- **Internal Padding:** 12px top and bottom, 14px sides, 10px between the first and second line.
- **First line:** the machine icon (20px, from the kind the device's presence names: laptop, all-in-one, compact or tower, and a plain monitor when it never said), 12px before the name (Title) over a detail line (Caption, or Address when the detail is the address); at right either the sparkline and reading, or a status chip. The reading has a 4px gap to its "ms" unit, and 10px separates sparkline from reading.
- **Sparkline:** the last eight round trips, one a second, drawn left to right in the reading's tone, right-aligned so the newest point sits beside the reading while the graph fills. The vertical scale starts at zero and never stands for less than 2 ms, so a steady link draws flat instead of magnifying jitter. It appears from the second sample.
- **Health:** the latest round trip sets the reading's tone: Reading Green under 15 ms, Signal Amber under 50 ms, Refusal Coral from 50 ms.
- **Selected:** 10px below the first line a hairline rule, then 10px below it the second line: at left the footnote ("Last used 3 min ago", "Not used yet") over the last stream line (Address type, "HEVC 4:4:4 10-bit · 2560×1440 · 60 Hz", only once a session has run from this PC); under them, when the device has settings of its own, a Caption line led by a 12px sliders glyph ("Own settings: H.264 4:2:0, 40 Mb/s, sound off"); at right the sliders and trash icon buttons and the primary action when the card has one. When the left column would not fit beside the buttons, it sits above them and the buttons align right 10px below. A card streaming to this PC shows its icon buttons alone.
- **Confirming Forget:** the second line becomes a Caption sentence ("Forget Mac Studio? Connecting again will need a new PIN from the device.") with Cancel and the destructive Forget aligned right. Selecting another card cancels the confirmation.
- **Interaction:** click selects; double-click or Enter performs the action when it is available. Tab reaches each card and selects it, so its buttons come next in order.
- **Accessibility:** a list item whose label is the name and whose description is the status, or the reading followed by "milliseconds"; it reports its selection.

### Inputs / Fields
- **Style:** a Label above the box with 6px between; the box is 36px tall, 10px radius, Inset Well fill, 1px `border-strong` outline, text inset 12px. Address and PIN use Field Mono.
- **Placeholder:** Placeholder Gray example values ("192.168.1.20 or macbook.local", "123 456"), hidden once anything is typed.
- **Focus:** the outline turns Focus Gray on any focus, including a click, because a text field needs to show where typing goes. Text selection is `#404040`.
- **Enter:** in Address moves to PIN; in PIN submits.
- **Disabled:** both fields lock while pairing runs.

### Notices
- **Style:** coral on its matched surface: `error-surface` fill, 1px `error-border`, 10px radius, 10px padding (12px on the left), Body text in Refusal Coral, wrapping.
- **Uses:** a session that ended with a reason, shown above the list with a Dismiss icon button; a pairing failure, shown under the PIN field without one.

Settings pages also show a refused value, an unreadable settings file or a file that would not open in a dismissable notice at the top of the page.

### Settings Rows
A Label over an optional Caption explanation at left, and one control. Each row comes from `pages.rs`, so a page lists only settings that work.
- **Toggle:** a 36 by 20 pill track at right. On: Chalk Key track with a Graphite Ink knob at the right. Off: Muted Graphite track with a Chalk Dust knob at the left. The whole row is the hit target; Space or Enter flips it; accessible role switch; a 2px Focus Gray border on the track, Tab only.
- **Choice:** two to four short options under the label in a 34px Inset Well track with a `border-strong` hairline and 10px radius. The chosen option sits on a Muted Graphite pill with a `border-strong` hairline, 7px radius, in Chalk White; the others are Chalk Dust and take a Chip Slate hover. Options share the width equally. Arrow keys move the choice; accessible roles tab list and tab.
- **Select:** for longer lists (formats, sound devices). A 200 by 32 box at right with the chosen option and a chevron; clicking opens the options inline under the row in a Graphite Card panel with a `border-strong` hairline, the chosen one checked. On a device's page a value that follows every device shows in Chalk Dust.
- **Number:** a 76 by 32 Field Mono box with the unit after it; empty shows the placeholder ("Auto", or "Same" on a device's page). Enter or leaving the box applies it; a value out of range is refused in a notice and the box shows the stored value again.
- **Override:** on a device's page, the explanation says what every device has ("Every device: Auto format"), and the reset arrow appears beside a value the device sets itself.
- **Section line:** on the index, the section's title (Label) over its values (Caption) with a forward chevron, filling with Muted Graphite on hover.

### Navigation
- **Title bar:** the app mark and the wordmark on the list page; the back chevron and the page title on every other page. The list page's bar carries Pair a device (plus, once at least one device exists; with none, the empty state's primary button is the only way in) and Settings (gear). It behaves as Windows' own: the stretch between the title and the actions moves the window, a right-click or Alt+Space opens the system menu, and the edges resize. There is no maximise button and the window cannot be maximised, so a double-click on the bar does nothing. Minimise and close are drawn in thin 1px strokes in a 10px square; under the pointer minimise takes `muted`, pressed `border-strong`, and close turns Windows' red #c42b1c with a white cross. While the window is inactive the title and caption glyphs fade to `placeholder`. Every button has a screen reader name (Back, Pair a device, Settings, Minimise, Close) and takes keyboard focus with the focus ring.
- **Footer:** the version, "v" and the number ("v0.1.0"), without the name the title bar already shows.

### Tray Icon and Menu
A native Windows system tray icon with the app icon and the tooltip "deskstream". A left click opens the window. The menu is the operating system's own: Open deskstream, a separator, one entry per device by its name or nickname ("Connect to Mac Studio" when it answers or is still being checked, "Mac Studio (connected)" when streaming here, "Mac Studio (offline)" greyed out otherwise), a separator, Quit. The menu is not themed; it follows Windows.

### Session Overlay
Cards over the picture in the corner Settings name, always dark whatever the theme, since they sit on someone's screen. Each is an opaque Graphite Card with a 1px `border-strong` hairline, 10px radius, 8px from the window's edges and 6px apart; sizes are in points on the Mac and DIPs on Windows, so both clients draw them the same size to the eye. Words are Inter at 12px, measurements JetBrains Mono, with the round trip in its health hue.
- **Compact:** one 30px strip: the display (Medium) and "1 of 2" in Chalk Dust, the format in Mono, then fps, Mb/s, total and round trip as a figure and its unit, and a clipboard glyph while sharing.
- **Full:** a 268px card: the display line, format and size, the rates, then a rule, the stages as label and right-aligned figure (Total and Glass to glass in Medium and Mono SemiBold), the dropped counts and the estimate's footnote, then a rule, the sound, microphone and clipboard.
- **Notices:** one 32px line at 13px with a 14px glyph. A warning is the amber triple; a clipboard notice is a Graphite Card and names the device ("Clipboard shared with Mac Studio").
The stats card stays nearest its corner, with notices stacked away from it.

### Session Menu
The session's controls over the picture, always dark like the overlay and drawn by the same code on both clients, in the same units.
- **Button:** a 28px Graphite Card square, 10px radius, `border-strong` hairline, holding the app mark at 18px. It sits top centre, 8px from the edges, until dragged. It rests at 30% opacity and comes to full within 96px of the pointer over 120ms, easing out; at once under reduced motion. Hover or drag fills it `muted`; dragging or open turns its hairline `selected-border`.
- **Panel:** 312px wide, 14px radius, 8px from the button (below it, or above when there is no room). The device's name in Inter SemiBold 14px and the stream in JetBrains Mono 12px Chalk Dust, a rule, then labelled groups. Display is the launcher's select at full width: a 32px `field-surface` field with a 10px radius, a `border-strong` hairline (`focus` while open or focused), a 16px monitor glyph, the display's name at 14px, its place ("1 of 3") in JetBrains Mono 12px Chalk Dust and a chevron. It unrolls its list inline below, pushing the rows down: a `card` box with a `border-strong` hairline and a 10px radius, padded 4px, 32px options with a 7px radius, a check in the shown display's glyph slot, and, after a rule, New display with a plus when the device makes displays. Each option leaves its right end free for an action of its own. Video is Quality or Low latency as two segments in a `field-surface` well, the chosen one filled `muted`. Then the toggles as 32px rows: a 16px Lucide glyph, the label at 14px, the shortcut's key in Chalk Dust and a 36px switch (on is `primary` with a `primary-fg` knob). Hovered rows take a `chip-neutral-surface` fill inset 4px; the keyboard's place is a `focus` hairline. Disconnect is an outlined 10px-radius button beside a one-line note of the shortcut chord.

## Do's and Don'ts

### Do:
- **Do** take colors from the `Theme` global and add a token there before using a new value. The neutral chip, field, placeholder and selection grays are still written inline in their components.
- **Do** lead an answering card with its reading (JetBrains Mono 600, 18px) and the eight-sample sparkline, both in the tone of the latest round trip.
- **Do** keep one primary (Chalk Key) button per view, and keep a disabled primary visible when it explains what the card would do.
- **Do** show keyboard focus as a 2px Focus Gray ring (or border swap on cards and fields) and only after Tab, except in text fields, which show focus on any focus.
- **Do** give every interactive element an accessible role and label, and Enter or Space activation.
- **Do** write statuses as one or two upper-case words and every other label in sentence case; write "deskstream" in lower case everywhere.
- **Do** make every refusal say what to do next: "Pair it again", "Update deskstream on the device", "Check the six digits the device shows and try again".
- **Do** end full-sentence notices and failure reasons with a period, capitalizing a lower-case reason from the network layer when it stands alone.
- **Do** say time as plain phrases ("just now", "3 min ago", "2 h ago", "yesterday", "4 days ago") and readings to a tenth of a millisecond below 100 ms.
- **Do** call the machines "the device" and "this PC", and name a platform only where the text is about that platform ("On a Mac, apps hear it as BlackHole 2ch").

### Don't:
- **Don't** add shadows, gradients, blur or glass; separate surfaces with a gray step and a 1px hairline.
- **Don't** show both a reading and a status chip on one card, or put a Connect button on every card; actions appear on the selected card only.
- **Don't** use a signal hue for decoration or outside its meaning, and don't use status dots or icon tiles to show state; icons sit bare, in the color of the text they lead.
- **Don't** use JetBrains Mono for names or sentences, or tracked capitals outside a chip.
- **Don't** open dialogs, sheets or tabs; pairing and settings are pages behind a back arrow.
- **Don't** add motion that only decorates, or any loop but the loader; keep every transition under half a second, easing out, and zero when Windows' Animation effects is off.
- **Don't** use font glyphs for icons or draw new ones freehand; add Lucide's path data to the `Icon` component, or draw a missing shape in its 24-unit, 2-unit-stroke style.
- **Don't** invent states a real check did not report; every status in the card comes from the presence watch.
