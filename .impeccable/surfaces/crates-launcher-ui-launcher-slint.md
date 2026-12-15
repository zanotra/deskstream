---
version: 1
slug: "crates-launcher-ui-launcher-slint"
primary_target: "crates/launcher/ui/launcher.slint"
related_targets: ["crates/launcher/ui/windows.slint"]
---

## Scope

The Windows launcher window and its tray menu (`crates/launcher/ui/`). Mode: Operate. One person, often with several Macs, opens it from the tray to see which Mac answers and connect, and less often pairs a new Mac or changes two settings.

## Direction contract

THESIS: A paired Mac is a live instrument, not a contact. Each card leads with the Mac's current round trip as a reading, so the list answers "which one is up, and how fast" before anything is clicked. It refuses the default device list of icon tiles, status dots and a connect button on every row.

OWN-WORLD: Graphite and chalk. Near-black ground (#0a0a0a), graphite cards (#171717) with 1 px hairline borders and 14 px radii, chalk text (#fafafa / #a3a3a3), one green for a healthy reading (#4fbf86), amber for in use or streaming, coral for refusals. Inter for words, JetBrains Mono for readings and addresses. Statuses are small tracked capitals in outlined chips. No shadows, gradients or glass.

STORY: The visitor sees which Macs answer and their round trip, trusts the reading because it moves every second, selects one and connects. When something is wrong the card says what to do: pair again, update, or wait for the Mac.

FIRST VIEWPORT: A 420 by 600 window. "Your Macs" top left, a quiet "+ Pair a Mac" top right. Cards stacked below, each with the name and address on the left and an 8-sample sparkline plus a large mono reading on the right. The selected card opens a second line with "Last used", Forget and the primary Connect. A footer counts Macs and online ones beside the settings gear.

FORM: Plant Notice instrument panel in a small window, first on the ordered list; seed:e2ff3a445ebd1f68

FINISH: unreviewed and undocumented is unfinished; this build ends with the finish review, the verdict, DESIGN.md, and every shipping raster carrying its provenance
