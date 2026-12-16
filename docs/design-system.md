# PDM Desktop Design System & UI Architecture Specification (v1)

> **Status:** Phase 1 Design Freeze (Normative for Phase 2 React/TypeScript + Tailwind CSS v4 + Tauri v2 on Windows 11 22H2+)  
> **Co-Design Attribution:** Co-designed and sharpened directly with **Claude Code CLI (`bigcode-claude/claude-opus-5-5:high[1m]`)**, and contract-reconciled against [architecture.md](architecture.md), [protocol-and-ipc.md](protocol-and-ipc.md), and [media-extension-ux.md](media-extension-ux.md).  
> **Source of Truth:** Section 6 (`tokens.css`) is normative for styling; Section 8 maps every UI component directly onto the frozen [protocol-and-ipc.md](protocol-and-ipc.md) v1 REST/WebSocket/Tauri-Channel contracts. **MUST** fails QA if missing; **SHOULD** requires written justification to deviate.

---

## 0. Executive Brief & Key Co-Design Refinements (Claude Opus 5.5 High)

PDM is a **quiet instrument**—calm at rest, razor-sharp when bytes are moving:
- **Native Windows 11 Frame:** True DWM Mica backdrop, Windows 11 Snap Layouts (`HTMAXBUTTON`), `Segoe UI Variable` optical instances, and real Windows caption buttons.
- **Authentic Apple Editorial Restraint:** One disciplined accent, 1px hairlines instead of boxes, tinted (never solid) row selection, tabular numerics, zero idle motion, and Undo over modal dialogs.
- **Data-Only Motion:** Only live data moves (active write-heads, global speed pill, speed sparklines). Twenty concurrent downloads feel like macOS Activity Monitor / Disk Utility, never a 2005 slot machine.

### Key Design Decisions from Claude Opus 5.5 High Collaboration

| # | Design Challenge | Co-Designed Binding Decision |
|---|---|---|
| **1** | Apple HIG beauty on Windows 11 without feeling like a fake macOS clone | Pair **native Windows 11 chrome** (Mica L-frame, 46×52 caption buttons, Snap Layouts, Fluent System Icons, `Segoe UI Variable`) with **Apple craft** (editorial type hierarchy, concentric radii, hairline separation, tinted selection, tabular metrics, slide-over Inspector, sheet dialogs). Never ship traffic lights or unlicensed SF fonts. |
| **2** | Pure Apple Blue `#007AFF` fails WCAG AA with white text (`4.0:1`) | Split semantic hues into four strict roles (`graphic`, `text`, `tint`, `fill`). `#007AFF` is graphics-only; text-bearing accent fills use Apple web blue **`#0071E3`** (`4.7:1` Light) / **`#0A74DA`** (`4.8:1` Dark). Delete Tailwind's default palette (`--color-*: initial`) so unapproved colors cannot compile. |
| **3** | Making 8–16 concurrent work-stealing workers legible without 2005 IDM rainbow boxes | Single pill-shaped **Canvas 2D Dynamic Segment Visualizer** driven by `protocol-and-ipc.md`'s 96-byte 128-bin `SegmentMap` + Inspector `Worker[]`. Punch **1-device-px `destination-out` seams** between adjacent workers so you see "8 workers" with **one calm hue**, and apply write-head glow **only** on hovered/selected rows and the Inspector (*Serenity Rule S8*). |
| **4** | Zero-jank 60fps updates across 10,000+ rows | Split **React (structure)** from an imperative **`LiveLayer` (motion)**: byte progress and speeds never trigger React renders; text writes imperatively at `4 Hz` (`min-width` in `ch`, `tabular-nums`), while one shared `rAF` scheduler paints only dirty/animating canvases and stops completely at idle (`0%` idle CPU). |
| **5** | Unambiguous color taxonomy with future BitTorrent/Magnet support | Reserve **Teal** (`#0E8FA6` / `#40C8E0`) for Torrents/Magnets instead of Indigo (which blurs between Accent Blue and Media Purple). |
| **6** | Zero idle WebView2 RAM (`architecture.md` `<12 MiB` daemon budget) | `pdm-daemon.exe` owns the always-resident native Win32 tray; closing `pdm-ui.exe` destroys all WebView2 controllers and exits the process (`0 bytes` idle). The Acrylic tray mini-popover runs ephemerally and exits after idle dismissal. |

---

## 1. Design Philosophy & Apple-on-Windows 11 Craft

### 1.1 Three-Layer Material Model

| Layer | Role | Windows 11 Material | Apple Analogue | Surface |
|---|---|---|---|---|
| **Frame** | Long-lived window chrome | **Mica** (DWM backdrop; transparent WebView2 region) | Sidebar vibrancy | Collapsible Sidebar + 52px unified Toolbar (L-shaped frame) |
| **Canvas** | Primary user data | Opaque sheet with `10px` top-left radius | Content well | Download list + docked Inspector pane |
| **Glass** | Transient overlays | **Acrylic** (tray flyout) / `backdrop-filter` (in-window overlays) | Popover / sheet material | Menus, speed/omnibox popovers, New Download sheet, overlay Inspector, toasts |

**Canvas Geometry:** Sits below the `52px` toolbar and right of the sidebar, flush with the window's bottom and right edges, framed by a `10px` top-left corner radius and crisp `1px` `--pdm-separator` hairlines along its top and left edges. When the sidebar collapses into hidden mode (`< 760px`), the top-left radius becomes `0` and the hairline runs along the top edge only.

### 1.2 Native Windows 11 vs. Fake macOS (Hard Rules)

| MUST (Windows 11 Native) | MUST NOT (Fake macOS) |
|---|---|
| Real Windows caption buttons top-right (`46 × 52px`, `Segoe Fluent Icons` glyphs, `#C42B1C` close hover) | Traffic-light dots or left-side window buttons |
| Native Win11 **Snap Layouts** flyout on maximize hover (`WM_NCHITTEST` → `HTMAXBUTTON`) | Custom maximize button that breaks `Win+Z` / Snap |
| `Segoe UI Variable` (`Text`/`Display`/`Small`) primary stack; SF Pro strictly local fallback | Bundling licensed SF Pro or SF Symbols assets |
| Fluent UI System Icons (MIT, Regular, 16/20px) | Mixed icon weights or two-tone glossy icons |
| `3 × 16px` sliding accent indicator pill on selected sidebar item (Win11 NavigationView DNA) | Solid bright blue full-row sidebar highlight |
| Windows native toasts (unfocused only), `ITaskbarList3` taskbar progress, `SHOpenFolderAndSelectItems` ("Show in Explorer") | Fake in-app notification center or bouncing dock badges |
| Default arrow cursor on buttons; `cursor: pointer` on real `<a href>` links only | `cursor: pointer` on every button (reads like a webpage) |
| Honor Windows Transparency Effects, Animation Effects, Contrast Themes (`forced-colors`), and opt-in OS accent color | Ignoring OS accessibility/backdrop preferences |

### 1.3 The 11 PDM Serenity Rules (Code-Review Enforced)

| # | Rule | Enforcement |
|---|---|---|
| **S1** | **One accent.** Blue means interactive or active transfer—nothing else. | Tailwind default color palette wiped (`--color-*: initial`); lint rule `pdm/no-arbitrary-color` rejects raw hex/rgb in TSX. |
| **S2** | **Max one semantic hue per row** (excluding `9px` protocol micro-badge). | Failed rows show red bar + red status text only; completed rows show a green check and fade out the progress bar. |
| **S3** | **Zero idle motion.** If bytes aren't moving, pixels aren't moving. | Shared `rAF` loop cancels itself when no visible row is animating. Probing indeterminate shimmer waits `300ms` before showing. |
| **S4** | **Metrics update ≤ 4 Hz and never jitter horizontally.** | `.metric` (`tabular-nums lining-nums`), fixed `min-width` in `ch`, right-aligned, imperative `textContent` writes only when formatted string changes. |
| **S5** | **Two lines of text per row maximum.** | Fixed row anatomy (§5.5); extended telemetry lives in the Inspector Drawer. |
| **S6** | **No row borders, no zebra striping.** | Rows separate through `76px` vertical rhythm and soft hover/selection fills. |
| **S7** | **List order freezes under the cursor.** | While pointer or keyboard focus is inside the list, structural re-sorts queue and apply `400ms` after leave. |
| **S8** | **Glow is earned.** | Write-head glow & leading-edge sheen render only on hovered/selected rows and in the Inspector. |
| **S9** | **Errors are quiet, never modal.** | Red bar + clear status line + inline `Retry` button; background completion toasts batch cleanly when unfocused. |
| **S10** | **Undo over confirmation dialogs.** | Remove/Cancel execute immediately with a `6 s` Undo toast; confirmation dialogs appear **only** for "Delete file from disk". |
| **S11** | **No modal progress windows. Ever.** | Progress lives exclusively in rows, the Inspector, the tray mini-popover, and the Windows taskbar button. |

---

## 2. Color & Surface Token System (Light & Dark Modes)

All tokens are defined verbatim in `apps/pdm-ui/src/styles/tokens.css` (§6). Contrast ratios are WCAG 2.x measured against primary canvas (`#FFFFFF` Light / `#1A1A1C` Dark). `data-theme="light" | "dark"` on `<html>` MUST always invoke Tauri's `window.setTheme()` so DWM updates `DWMWA_USE_IMMERSIVE_DARK_MODE` in lockstep.

### 2.1 Backdrop & Surfaces

| Token | Light | Dark | Role |
|---|---|---|---|
| `--pdm-frame-tint` | `rgb(246 246 248 / 0.25)` | `rgb(255 255 255 / 0.035)` | Painted over Mica on sidebar + toolbar to calm wallpaper bleed |
| `--pdm-frame-fallback` | `#F3F3F3` | `#202020` | Solid `<html>` fallback (`data-backdrop="solid"` / unfocused / battery saver; matches Win11 `SolidBackgroundFillColorBase`) |
| `--pdm-canvas` | `#FFFFFF` | `#1A1A1C` | Opaque content well (darker than frame in Dark Mode per Apple HIG) |
| `--pdm-surface-inspector` | `#FAFAFB` | `#1E1E20` | Docked Inspector split pane |
| `--pdm-surface-grouped` | `rgb(0 0 0 / 0.025)` | `rgb(255 255 255 / 0.035)` | Grouped cards (probe result card, Inspector stat wells) |
| `--pdm-surface-control` | `#FFFFFF` | `rgb(255 255 255 / 0.06)` | Text fields, secondary buttons |
| `--pdm-surface-glass` | `rgb(250 250 252 / 0.78)` | `rgb(38 38 41 / 0.74)` | Floating glass overlays (paired with `--pdm-glass-filter`) |
| `--pdm-glass-filter` | `blur(32px) saturate(180%)` | `blur(32px) saturate(150%)` | Non-scrolling overlays only (≤ 3 simultaneous) |
| `--pdm-surface-glass-solid` | `#FAFAFC` | `#2A2A2D` | `prefers-reduced-transparency` / solid fallback |
| `--pdm-surface-tray` | `rgb(252 252 252 / 0.55)` | `rgb(44 44 44 / 0.55)` | Over native Win11 Acrylic in tray mini-popover |
| `--pdm-surface-tray-solid` | `#F9F9F9` | `#2C2C2C` | Acrylic fallback |
| `--pdm-scrim` | `rgb(0 0 0 / 0.16)` | `rgb(0 0 0 / 0.42)` | Behind New Download sheet only |

### 2.2 Interactive Fills, Hairlines & Focus

| Token | Light | Dark | Usage |
|---|---|---|---|
| `--pdm-fill-hover` / `--pdm-fill-pressed` | `rgb(0 0 0 / 0.04)` / `0.07` | `rgb(255 255 255 / 0.06)` / `0.09` | Ghost & icon buttons |
| `--pdm-fill-control` | `rgb(0 0 0 / 0.05)` | `rgb(255 255 255 / 0.07)` | Search box, segmented track, global speed pill, filter chips |
| `--pdm-row-hover` | `rgb(0 0 0 / 0.035)` | `rgb(255 255 255 / 0.04)` | Download row hover |
| `--pdm-row-selected` / `-hover` | `rgb(0 113 227 / 0.10)` / `0.13` | `rgb(10 132 255 / 0.20)` / `0.24` | Tinted selection (preserves semantic graphics inside rows) |
| `--pdm-row-selected-blurred` | `rgb(0 0 0 / 0.055)` | `rgb(255 255 255 / 0.07)` | Unfocused window selection (`data-window-focus="false"`) |
| `--pdm-side-hover` / `-selected` | `rgb(0 0 0 / 0.04)` / `0.065` | `rgb(255 255 255 / 0.05)` / `0.085` | Sidebar item fills (3×16px pill carries accent color) |
| `--pdm-caption-hover` / `-pressed` | `rgb(0 0 0 / 0.0373)` / `0.0241` | `rgb(255 255 255 / 0.0605)` / `0.0419` | Exact Win11 `SubtleFill` caption buttons |
| `--pdm-close-hover` / `-pressed` | `#C42B1C` / `rgb(196 43 28 / 0.9)` | `#C42B1C` / `rgb(196 43 28 / 0.9)` | Native close button (glyph turns `#FFFFFF`) |
| `--pdm-separator` | `rgb(0 0 0 / 0.075)` | `rgb(255 255 255 / 0.075)` | Real `1px` structural border hairlines (snaps cleanly at 125%/150%/175% DPI) |
| `--pdm-border` / `--pdm-border-strong` | `rgb(0 0 0 / 0.12)` / `0.16` | `rgb(255 255 255 / 0.10)` / `0.14` | Control borders / floating glass inner border |
| `--pdm-ring-outer` | `transparent` | `rgb(0 0 0 / 0.55)` | Dark-mode machined double-border outer ring |
| `--pdm-highlight` / `-glass` | `transparent` | `rgb(255 255 255 / 0.06)` / `0.09` | Dark-mode `inset 0 1px 0` top bevel highlight |
| `--pdm-focus` | `#0071E3` | `#409CFF` | `2px solid` focus ring (offset `1px`; rows `-2px`) |

### 2.3 Text Hierarchy

| Token | Light (Contrast) | Dark (Contrast) | Usage |
|---|---|---|---|
| `--pdm-fg` | `#1D1D1F` (`16.8:1`) | `#F5F5F7` (`16.9:1`) | Titles, filenames, primary metrics |
| `--pdm-fg-secondary` | `#55555C` (`7.4:1` / `6.5:1` frame) | `#AEAEB5` (`7.9:1` / `6.8:1` frame) | Metadata, sidebar labels, section headers |
| `--pdm-fg-tertiary` | `#6E6E76` (`5.1:1`) | `#8A8A92` (`5.1:1`) | Timestamps, placeholders, chart ticks (**Canvas/Glass only — banned on Mica frame**) |
| `--pdm-fg-disabled` | `#A8A8AE` | `#5A5A60` | Disabled controls only |
| `--pdm-on-accent` | `#FFFFFF` (`4.7:1` on `accent-fill`) | `#FFFFFF` (`4.8:1` on `accent-fill`) | Primary button & badge text |

### 2.4 Semantic Accents

| Role | Light Graphic | Light Text | Light Tint | Dark Graphic | Dark Text | Dark Tint |
|---|---|---|---|---|---|---|
| **Accent / Active** | `#007AFF` | `#0066CC` (`5.6:1`) | `rgb(0 122 255 / 0.10)` | `#0A84FF` | `#409CFF` (`6.0:1`) | `rgb(10 132 255 / 0.18)` |
| ↳ `accent-fill` / hover / press | `#0071E3` / `#0077ED` / `#0068D1` | — | — | `#0A74DA` / `#1A80E6` / `#0966C0` | — | — |
| **Success / Completed** | `#1E9E4A` | `#157A38` (`5.4:1`) | `rgb(30 158 74 / 0.12)` | `#30D158` | `#32D74B` | `rgb(48 209 88 / 0.16)` |
| **Warning / 429 / Retry / Disk** | `#C77700` | `#9A5B00` (`5.4:1`) | `rgb(199 119 0 / 0.12)` | `#FF9F0A` | `#FFB340` | `rgb(255 159 10 / 0.16)` |
| **Destructive / Failed** | `#E0352B` | `#C4261D` (`5.6:1`) | `rgb(224 53 43 / 0.10)` | `#FF453A` | `#FF6961` | `rgb(255 69 58 / 0.16)` |
| **Media / HLS / DASH / Mux** | `#9B4FD9` | `#8A3FC8` | `rgb(155 79 217 / 0.12)` | `#BF5AF2` | `#D08CF7` | `rgb(191 90 242 / 0.18)` |
| **Torrent / Magnet (Phase 4)** | `#0E8FA6` | `#0B6E80` (`5.9:1`) | `rgb(14 143 166 / 0.12)` | `#40C8E0` | `#5AD4EA` | `rgb(64 200 224 / 0.16)` |
| **Neutral / Paused** | `#8E8E95` | `fg-secondary` | `rgb(0 0 0 / 0.05)` | `#7C7C84` | `fg-secondary` | `rgb(255 255 255 / 0.07)` |

*Optional "Use Windows accent color"* (Settings → Appearance, off by default): derives OKLCH lightness preserving hue/chroma so `accent-fill` and `accent-text` always pass `≥ 4.5:1` AA; semantic status hues never change.

### 2.5 Live Dynamic Segment Visualizer Palette

Drawn strictly bottom-to-top with zero per-worker rainbow hues:

| Token | Light | Dark | Layer Meaning |
|---|---|---|---|
| `--pdm-seg-track` | `rgb(0 0 0 / 0.075)` | `rgb(255 255 255 / 0.10)` | Unclaimed / remaining range |
| `--pdm-seg-done` | `#007AFF` | `#0A84FF` | Completed chunks (from 128-bin `SegmentMap` bitmap) |
| `--pdm-seg-reserved` | `rgb(0 122 255 / 0.28)` | `rgb(10 132 255 / 0.34)` | Active worker claimed tail `[cursor_byte, end_excl)` (Inspector / expanded) |
| `--pdm-seg-head` | `#0047C2` | `#D6EAFF` | `2px` active worker write-head tick |
| `--pdm-seg-head-glow` | `rgb(0 122 255 / 0)` | `rgb(10 132 255 / 0.85)` | `shadowBlur: 6` (Dark mode, hovered/selected/Inspector only — S8) |
| `--pdm-seg-sheen` | `#5AA9FF` | `#5EB0FF` | `12px` leading-edge gradient to head (hovered/selected/Inspector only) |
| `--pdm-seg-stalled` / `-reserved` | `#C77700` / `rgb(199 119 0 / 0.26)` | `#FF9F0A` / `rgb(255 159 10 / 0.30)` | Stalled / 429-backoff worker head & range |
| `--pdm-seg-paused` | `#8E8E95` | `#7C7C84` | Durable completed chunks while paused |
| `--pdm-seg-failed` / `-track` | `#E0352B` / `rgb(224 53 43 / 0.12)` | `#FF453A` / `rgb(255 69 58 / 0.16)` | Preserved chunks on failure |
| `--pdm-seg-complete` / `-flash` | `#1E9E4A` / `#34C759` | `#30D158` / `#6EE38A` | `0ms` snap to flash → `420ms` settle to complete |
| `--pdm-seg-mux` | `#9B4FD9` | `#BF5AF2` | Lossless HLS/DASH muxing progress |
| `--pdm-seg-torrent` | `#0E8FA6` | `#40C8E0` | Phase 4 BitTorrent piece map |

**Windows Contrast Themes (`forced-colors: active`):** Canvas renderer swaps automatically to `Canvas` (track), `Highlight` (done / 40% reserved), `CanvasText` (head + `1px` bar outline).

---

## 3. Typography & Tabular Numeric Craft

### 3.1 Font Stacks & Optical Sizes
- `--font-sans`: `"Segoe UI Variable Text", "Segoe UI Variable", -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", system-ui, sans-serif` (12–19px)
- `--font-display`: `"Segoe UI Variable Display", "Segoe UI Variable", -apple-system, "SF Pro Display", "Segoe UI", system-ui, sans-serif` (≥ 20px)
- `--font-small`: `"Segoe UI Variable Small", "Segoe UI Variable Text", -apple-system, "SF Pro Text", "Segoe UI", system-ui, sans-serif` (≤ 11px)
- `--font-mono`: `"Cascadia Mono", "Cascadia Code", "SF Mono", ui-monospace, Consolas, monospace`
- `--font-glyphs`: `"Segoe Fluent Icons", "Segoe MDL2 Assets"` (Windows caption buttons ONLY)

### 3.2 Complete Type Scale

| Token | Family | Size / Line | Weight | Tracking | Usage |
|---|---|---:|---:|---:|---|
| `text-display` | display | `28 / 34px` | 600 | `-0.02em` | Empty-state headline, onboarding |
| `text-title1` | display | `20 / 26px` | 600 | `-0.012em` | Settings / Rules view header |
| `text-title2` | sans | `17 / 22px` | 600 | `-0.008em` | Inspector filename, New Download title |
| `text-title3` | sans | `15 / 20px` | 600 | `-0.004em` | Toolbar view title (`Active · 12`) |
| `text-row-title` | sans | `14 / 20px` | 500 | `-0.003em` | Download filename (comfortable) |
| `text-body` | sans | `13 / 18px` | 400 | `0` | Default UI copy, compact filename (500), buttons (600) |
| `text-meta` / `text-value` | sans | `12 / 16px` | 400 / 500 | `0` | Row metadata (`fg-secondary`) / Inspector values (`fg`) |
| `text-metric` / `-lg` / `-xl` | sans / display | `13/16` · `15/20` · `22/26` | 600 | `0` / `-0.01em` | Row speed / Inspector stats / Tray global speed |
| `text-section` | small | `11 / 14px` | 600 | `+0.01em` | Sidebar & Inspector section headers (sentence case, **never uppercase**) |
| `text-badge` / `text-caption` | small | `11 / 14px` | 600 / 400 | `+0.01em` | Status pills, count chips / tooltips, chart ticks |
| `text-micro` | small | `9 / 10px` | 700 | `+0.04em` | Protocol micro-badge ONLY (`HLS`, `DASH`, `H3`, `MAG`) |
| `text-mono` / `-sm` | mono | `12/16` · `11/14` | 400 | `0` | URLs, headers, hashes / connection byte ranges |

### 3.3 Tabular Numeric & Formatting Rules (`apps/pdm-ui/src/lib/format.ts`)
- Every live number carries `.metric` (`font-variant-numeric: tabular-nums lining-nums`), right-aligned with fixed `ch` minimums: speed `9ch`, ETA `7ch`, percent `4ch`, bytes `8ch`.
- **Units:** SI (`1 kB = 1000 B`, macOS convention; IEC `KiB/MiB` opt-in in Settings), 3 significant digits with NBSP (`84.6 MB/s`, `1.42 GB`), `0 B/s` → `—`.
- **ETA:** `mm:ss` (`< 1h`), `h:mm:ss` (`< 24h`), `1 d 4 h` (`≥ 24h`), unknown `—:——`; hysteresis suppresses churn unless delta `≥ 2 s` or `1 s` elapsed.
- **Percent:** `Math.floor(fraction_ppm / 10_000)`, capped at **`99%`** until `status === "completed"` — **never display `100%` on an unfinished file**.

---

## 4. Spacing, Concentric Radii, Borders & Elevation

- **4px Base Grid** (`--spacing: 4px`): list inset `8px` horizontal / `6px` top; row inner padding `12px`, column gap `12px`; toolbar item gap `8px`, group gap `16px`; Inspector padding & section rhythm `16px`; dialog padding `20px`.
- **Concentric Radius Rule:** `r_inner = r_outer - padding` whenever `padding ≤ 8px`:
  - `rounded-xs` (`4px`): kbd hints, tray rows, micro-badge.
  - `rounded-sm` (`6px`): segmented thumb (`8 - 2`), menu items (`12 - 6`).
  - `rounded-md` (`8px`): buttons, inputs, segmented track, rail icons.
  - `rounded-lg` (`10px`): download rows, canvas top-left corner, probe card.
  - `rounded-xl` (`12px`) / `rounded-2xl` (`14px`): popovers & menus / New Download sheet.
  - `.squircle`: `border-radius: 9px` fallback; `border-radius: 12px; corner-shape: squircle;` where supported (36px file glyph).
- **Double-Border Dark Glass:** Dark floating glass pairs `1px solid var(--pdm-border-strong)` with `0 0 0 1px var(--pdm-ring-outer)` and `inset 0 1px 0 var(--pdm-highlight-glass)` for a machined Apple edge.
- **Z-Index Scale:** base `0` · toolbar `10` · overlay-sidebar/inspector `30` · popover `40` · scrim `50` · sheet `51` · toast `60` · tooltip `70`.

---

## 5. Information Architecture & Window Layout

### 5.1 Tauri v2 Window Chrome & Decoupled Lifecycle (`architecture.md` §8.2)

- **Main Window Config (`apps/pdm-ui/src-tauri/tauri.conf.json`):** `1180 × 760` default, `minWidth: 600`, `minHeight: 420`, `decorations: false`, `transparent: true`, `shadow: true`, `visible: false` (shown after first React commit + 1 `rAF` to eliminate white flash), `windowEffects: { effects: ["mica"] }`.
- **Full Exit on Close & `close_to_tray: false` Shutdown (Hard Rule):** Closing the main window persists window bounds, unsubscribes WebSocket events, destroys all WebView2 controllers, and **exits `pdm-ui.exe` completely (`0 bytes` idle RAM)**. Calling `.hide()` on close is prohibited (`pdm-daemon.exe` owns the native Win32 tray). When `settings.close_to_tray === false`, `src-tauri` first invokes `POST /api/v1/shutdown` (`Idempotency-Key`, returns `202 { draining: true }`) before destroying WebView2 and exiting so `pdm-daemon` records explicit quit intent (`protocol-and-ipc.md` §2.4).
- **Snap Layouts:** `apps/pdm-ui/src-tauri/src/snap.rs` (or pinned `tauri-plugin-decorum`) returns `HTMAXBUTTON` from `WM_NCHITTEST` over the `46 × 52px` maximize button so hovering shows the Windows 11 Snap flyout cleanly at 100%, 150%, and 200% DPI.
- **Backdrop Sync:** Rust sets `data-backdrop="mica" | "solid"` based on Windows build `≥ 22000`, `EnableTransparency === 1`, and Battery Saver state.

```text
┌────────── sidebar 228px (Mica) ──────────┬──────────────────── toolbar 52px (Mica) ────────────────────┬─ ─ ☐ ✕ ┐
│ [⇤]                                      │ Active · 12  [☰]   [~~~ 84.6 MB/s] [⏸ Pause All ▾] [⌕ Search ⌃K] [+ New] │
│ All Downloads                     1,204  ├╭────────────────────────────────────────────────────────────┬──────────┤
│ ▌Active                            ( 12 )│╯ canvas (opaque, r=10 top-left)                             │ inspector│
│ Completed                          1,180 │   virtualized 76px rows + 128-bin Canvas 2D Segment Bars…   │ 340px    │
│ Media Streams                         48 │                                                             │ docked   │
│ Torrents & Magnets                       │                                                             │          │
└──────────────────────────────────────────┴─────────────────────────────────────────────────────────────┴──────────┘
```

### 5.2 Responsive Breakpoints

| Window Width | Sidebar | Inspector | Toolbar Adaptation |
|---|---|---|---|
| `≥ 1280px` (`xl`) | Expanded `228px` | Docked `340px` (resizable `300–440px`) | Search `240px` |
| `1080–1279px` (`lg`) | Expanded `228px` | Docked `340px` | Search `200px` |
| `960–1079px` (`md`) | Expanded `228px` | Glass Overlay slide-over | Search `200px` |
| `760–959px` (`sm`) | Auto-collapse Rail `60px` | Glass Overlay | Search collapses to `28px` icon |
| `< 760px` | Hidden (glass overlay toggle) | Overlay (up to `340px`) | Sparkline hidden; Pause split → icon menu |

Row internals use CSS container queries (`@container list`): below `520px`, ETA moves inline into the metadata row and the right metrics column narrows to `96px`.

### 5.3 Collapsible Frosted Sidebar (`228px` / `60px` Rail)

Maps 1-to-1 onto `GET /api/v1/tasks` query parameters (`protocol-and-ipc.md` §3.4):

1. **Primary Library Views:**
   - **All Downloads** (`ArrowDownload`, no filter) · total count
   - **Active** (`ArrowSync`, `status ∈ {queued, probing, running, pausing, verifying, muxing, finalizing}`) · live accent count pill (hidden when 0; `6px` dot in rail mode)
   - **Completed** (`CheckmarkCircle`, `status=completed`) · count
   - **Media Streams** (`VideoClip`, `is_media=true` — captures HLS, DASH, and browser-sniffed progressive MP4/WebM) · count
   - **Torrents & Magnets** (`Magnet`, `kind=bittorrent`) · **Extensible Phase 4 Slot**: checks `Health.capabilities.includes("bittorrent")`. When absent (`preview` mode in Phase 2–3), renders cleanly with zero layout shift and opens a serene empty state (*"Magnet links & torrents arrive in a future update"*) without breaking navigation or schemas.
2. **Smart Categories** (`text-section`, sentence case, hover `+` opens category rule editor):
   - `Video` (`category=video`), `Audio` (`audio`), `Archives` (`archives`), `Software & Installers` (`software`), `Documents` (`documents`), `Images` (`images`), `Other` (`other`, shown when non-empty). Differentiated by monochrome Fluent glyph only (no rainbow category colors).
3. **Bottom Utility Anchor** (hairline inset `12px`):
   - `Rules & Limits` (`TopSpeed`), `Settings` (`Settings`), and compact **Daemon Health Line** (`h28`, `6px` dot + `Healthy · 9.4 MB` / `Reconnecting…`).
4. **Selection Pill:** `3 × 16px` `--pdm-accent` rounded pill at `x=0` sliding between sidebar items (`320ms --ease-spring`).

### 5.4 Unified Floating Top Toolbar (`52px`)

All controls are `28px` tall, vertically centered at `y=12`; spacers carry `data-tauri-drag-region`:
- **View Title** (`Active · 12`) + **View Options** (`Sort`, `Density: Comfortable/Compact`) + inline filter chips (replaced by bulk action bar `3 selected · Pause · Resume · Remove` on multi-select).
- **Live Global Speed Pill** (`h28`, `rounded-full`, `fill-control`): `36 × 14px` SVG sparkline (30 samples) + `ArrowDown` + `down_Bps` (`9ch` `.metric`) + accent `TopSpeed` icon when `effective_limit_Bps !== null`. Click opens a `300px` glass **Speed Limiter Popover** (presets `Off · 5 · 20 · 50 MB/s · Custom`, log slider, `Quiet mode` toggle, link to Schedules).
- **Pause/Resume All Split Control** (`POST /api/v1/tasks/batch` `pause_all` / `resume_all`): contextual primary button + `▾` menu (`Pause All`, `Resume All`, `Clear Completed`).
- **Omnibox Search** (`Ctrl+F` inline filter via `GET /api/v1/tasks?q=...`; `Ctrl+K` `560px` glass command popover; pasting a URL/magnet surfaces `"Download ‹host/…›"` as action #1).
- **`+ New Download` Primary CTA** (`accent-fill`, `elev-primary`, opens sheet §5.8).

### 5.5 Refined Download Row Anatomy (`76px` Comfortable / `56px` Compact)

```text
 ┌──────────────────────────────────────────────────────────────────────────────┐
 │ [36 squircle] │ ubuntu-24.04.1-desktop-amd…-amd64.iso         │   84.6 MB/s  │
 │         [H3]  │ releases.ubuntu.com · 1.42 GB of 4.20 GB · H3 │  33% · 00:32 │
 │               │ ▬▬▬▬▬▬▬▬▬▬▬▬▬╸░░░░▬▬▬▬▬╸░░░░░░░▬▬▬╸░░░░░───────────────────── │
 └──────────────────────────────────────────────────────────────────────────────┘
```

- **CSS-Only Middle Truncation:** `<span className="flex min-w-0"><span className="truncate">{head}</span><span className="shrink-0 whitespace-pre">{tail}</span></span>` where `tail` preserves `8 stem chars + .ext` (zero JS layout measurement).
- **File Glyph (`36 × 36` squircle):** `--pdm-surface-grouped` + `1px` `separator`, monochrome `20px` Fluent category icon. Bottom-right `9px` protocol micro-badge (`HLS`/`DASH` in `media`, `MAG` in `torrent`, `H3` in neutral; H1/H2 omitted) punched out with a `2px` row-background ring.
- **Canonical 12-State Mapping (`protocol-and-ipc.md` `TaskStatus`):**

| `TaskStatus` | Metadata Line (`text-meta`) | Accent Color | Right Metrics |
|---|---|---|---|
| `queued` | `host · Queued` | `fg-secondary` | `—` |
| `probing` | `host · Connecting…` | `fg-secondary` | `—` |
| `running` | `host · 1.42 GB of 4.20 GB · 8 connections · H2` | `fg-secondary` | speed / `33% · 00:32` |
| `running` (429 / backoff) | `Rate-limited (429) · retrying in 0:12` (driven by `Row.error` with `code: "RATE_LIMITED"`, `retryable: true`, `details: { upstream_status, retry_after_ms }`; clears on recovery) | `warning-text` | current speed / countdown |
| `pausing` | `Pausing · flushing checkpoint…` | `fg-secondary` | `33%` |
| `paused` | `Paused · 1.42 GB of 4.20 GB` (or `Waiting for disk space` if `DISK_FULL`) | `fg-secondary` (`warning-text` if `DISK_FULL`) | `33%` |
| `verifying` | `Verifying integrity…` | `fg-secondary` | `99%` |
| `muxing` | `Muxing to MP4 · lossless copy` | `media-text` | `99%` |
| `finalizing` | `Finalizing file…` | `fg-secondary` | `99%` |
| `completed` | ✓ `4.20 GB · Completed 2 min ago` | `success` check + `fg-secondary` | timestamp (`fg-tertiary`) |
| `failed` | `Failed · HTTP 403 · 1.42 GB kept` | `danger-text` | Inline **`Retry`** button (or **`Refresh Link`** if `AUTH_EXPIRED`) |
| `canceled` / `deleting` | `Canceled` / `Removing…` | `fg-tertiary` | `—` |

- **Hover Quick-Action Pill:** On `:hover` or `:focus-within` (not static selection), the right metrics crossfade (`120ms`) into a `32px`-tall floating pill with four `28 × 28` buttons: **Pause/Resume**, **Show in Explorer** (`POST /tasks/{id}/reveal`), **Inspect**, and **Cancel/Remove** (turns `danger` on hover).

### 5.6 Signature: Live Dynamic Segment Visualizer (128-Bin Canvas 2D)

Driven directly by `protocol-and-ipc.md` §4.3's **96-byte (128-char Base64URL) `task.segment_map`**:
- **Fixed Slot Geometry:** `10px` slot (`6px` rest → `10px` hover/selected) in comfortable rows; `8px` (`4px` → `8px`) in compact; `4px` in tray; `14px` (`10px` bar) in Inspector. Height tweens inside `<canvas>` (`180ms --ease-out`) with zero DOM reflow.
- **Decoding (`O(1)` allocation):** Each mounted row reuses one `Uint8Array(96)`:
  - Bytes `0..64`: unpack 128 × 4-bit bins (`0` = empty, `1..14` = partial alpha `val / 15`, `15` = solid `1.0`).
  - Bytes `64..96`: 32 × 8-bit worker cursor slots (`0..254` → `pos = slotByte / 254 * widthPx`, `255` = inactive).
- **Draw Order (Device-Pixel Snapped):**
  1. Clip to pill `roundRect(0, y, w, h, h / 2)`.
  2. Fill track (`--pdm-seg-track` or `--pdm-seg-failed-track`).
  3. Coalesce adjacent full bins (`=== 15`) into single filled rects (`--pdm-seg-done` / `paused` / `failed` / `mux` / `torrent`); paint partial bins (`1..14`) at proportional alpha for smooth sub-bin edges.
  4. When Inspector `Worker[]` ranges are available (`start_byte`, `end_excl`, `cursor_byte`), paint `[cursor_byte, end_excl)` in `--pdm-seg-reserved` and punch **1-device-px `destination-out` seams** at worker boundaries.
  5. Leading-edge `12px` sheen + `2px` `--pdm-seg-head` write-head ticks (dark-mode `shadowBlur: 6` **only** on hovered/selected rows and Inspector — S8).
- **60fps Interpolation & Work-Steal Animation:** Between 10–20 Hz telemetry frames, smooth cursor advance forward up to `1.5×` tick interval (never moving backward if overshoot occurs). When a worker's `end_excl` shrinks and a new `Worker.slot` appears at the split offset, tween donor tail shrink + thief head fade-in over `180ms --ease-out`.
- **0ms Merge Completion Flash:** On `task.completed`, snap whole bar in `0ms` to `--pdm-seg-complete-flash`, settle over `420ms` to `--pdm-seg-complete`, hold `2000ms`, then fade bar opacity to `0` (`320ms`) unless row is selected.
- **Accessibility:** `<canvas aria-hidden="true">` paired with a visually hidden `role="progressbar"` updated at `1 Hz`.

### 5.7 Slide-Over Inspector Drawer (`340px`)

Docked split-pane at `≥ 1080px` (resizable `300–440px`); glass slide-over (`280ms --ease-out`) below `1080px`. Populated by `GET /api/v1/tasks/{id}` (`Detail`) + `task.inspector_tick` (≤ 20 Hz):

1. **Header (sticky):** `36px` glyph + `text-title2` filename + status pill + primary actions (**Open**, **Show in Explorer**, **Copy URL**, and **Refresh Link** when `paused`/`failed` with `AUTH_EXPIRED` → `POST /tasks/{id}/refresh-source`).
2. **Speed Sparkline (`308 × 96px`):** Current / Avg / Peak `.metric` callouts + smooth 60-sample 1 Hz SVG area chart (`Detail.history[]`), `50%`/`100%` hairline gridlines, dashed Avg/Limit lines, and auto-flipped Peak callout.
3. **Segments & Active Connections:** `10px`-tall high-contrast Segment Visualizer + `0/25/50/75/100%` ticks + `28px` connection table from `Detail.workers[]` (`slot`, `start_byte–end_excl`, `ewma_Bps`, `protocol` chip `H1`/`H2`/`H3`, `rtt_ms`). Hovering a worker row spotlights its range on the visualizer (`120ms`).
4. **Media Tracks (`Detail.media`, HLS/DASH only):** Key/value grid showing video codec/res/fps/bitrate, selected audio track(s), encryption (`AES-128` vs DRM warning), fragment completion `counts[]`, and lossless output container (`MP4`/`MKV`).
5. **BitTorrent / Magnet (Phase 4 slot, hidden when `kind !== "bittorrent"`):** Piece map (`--pdm-seg-torrent`), Peers/Seeds/Ratio/Upload grid, Trackers accordion, selective file checkboxes.
6. **Request & Headers (collapsed accordion):** Redacted `display_url`, `header_names[]`, and explicit **Reveal** button calling `POST /api/v1/tasks/{id}/sensitive` (`fields: ["url", "headers"]`, auto-redacts after `30 s`; gracefully shows *"Credentials scrubbed on completion"* if `410 SECRET_EXPIRED`).

### 5.8 Smart "New Download" Sheet (`520px` Glass)

Triggered by `Ctrl+N`, `+ New Download`, `Ctrl+V` outside inputs, drag-and-drop URL, or omnibox:
- **Clipboard Auto-Detect:** Prefills valid `http(s)://`, `.m3u8`/`.mpd`, or `magnet:?` (once per unique clipboard value, pre-selected so typing replaces immediately).
- **Live Probe Card (`POST /api/v1/probe`, `250ms` debounce):** Shows filename (click-to-rename), size/estimated size, `Resumable` vs `Single connection` pill, `H2`/`H3` chip, auto-selected Smart Category folder (`suggested_category`, `suggested_path`), and for HLS/DASH streams inline **Quality Variant** (`variants[]`) + **Audio Track** (`tracks[]`) + **Container** (`mp4`/`mkv`) selectors. If `magnet:?` is pasted before Phase 4 (`422 UNSUPPORTED_SOURCE`), renders a calm inline preview notice.
- **Controls:** Folder picker (auto category default + 5 recents + native Browse), Connections segmented preset (`Auto` / `Conservative 4` / `Turbo 16`), Speed limit selector, collapsible `Headers, Auth & Cookies` disclosure (`interpolate-size: allow-keywords`), and Footer (**Add Paused** `Ctrl+Enter` / **Download** `Enter` — starts immediately even mid-probe!).

### 5.9 Minimal System Tray Mini-Popover (`340 × 420px` Acrylic)

- **Ownership & `<12 MiB` RAM Compliance (`architecture.md` §2 & §8.2):** The tray icon and right-click context menu live in `pdm-daemon.exe` (pure Win32 `Shell_NotifyIconW`). Left-clicking the tray spawns `pdm-ui.exe --tray` (ephemeral frameless Tauri Acrylic popover window, `windowEffects: ["acrylic"]`, `DWMWCP_ROUND`, subscribed at `hz: 2, maps: []`), anchored `12px` above the taskbar icon. On blur/dismiss, if no main window is open, the tray webview destroys cleanly after a brief warm grace (`15–30 s`) and exits so idle RAM stays strictly `< 12 MiB`.
- **Layout (`420px` exact):** `60px` Header (`text-metric-xl` global speed + `96 × 32px` sparkline + `active · queued` count) → `220px` Top-4 Active Rows (`52px` each: glyph, middle-truncated name, `% · speed · ETA`, `4px` progress bar, Pause/Resume; or *"All quiet"* + 3 recent completed) → `32px` Quick-Add URL paste input → `46px` Footer (**Open PDM**, Quiet mode moon toggle, speed limit presets).

### 5.10 Keyboard Map (Desktop)
`Ctrl+N` / `Ctrl+V` New Download · `Ctrl+K` / `Ctrl+F` Omnibox / Filter · `↑/↓/Shift/Ctrl+A` Select · `Space` Pause/Resume · `Enter` / `Ctrl+Enter` Open / Show in Explorer · `Ctrl+I` Toggle Inspector · `Delete` / `Shift+Delete` Remove (Undo) / Delete File (Confirm) · `Ctrl+Shift+P` / `R` Pause/Resume All · `Ctrl+B` Toggle Sidebar · `Ctrl+1..5` Views · `Ctrl+,` Settings · `Esc` Close overlay.

---

## 6. Tailwind CSS v4 Token Specification (`apps/pdm-ui/src/styles/tokens.css`)

Ready to drop directly into `apps/pdm-ui/src/styles/tokens.css` and import once from `main.tsx`:

```css
/* ==========================================================================
   PDM Design Tokens — Tailwind CSS v4 (Normative)
   Zero raw hex/rgb colors permitted in component files.
   ========================================================================== */
@import "tailwindcss";

@custom-variant dark            (&:where([data-theme="dark"], [data-theme="dark"] *));
@custom-variant win-blurred     (&:where([data-window-focus="false"], [data-window-focus="false"] *));
@custom-variant solid-backdrop  (&:where([data-backdrop="solid"], [data-backdrop="solid"] *));
@custom-variant compact         (&:where([data-density="compact"], [data-density="compact"] *));

:root {
  color-scheme: light;

  /* Frame & Surfaces */
  --pdm-frame-tint: rgb(246 246 248 / 0.25);
  --pdm-frame-fallback: #F3F3F3;
  --pdm-canvas: #FFFFFF;
  --pdm-surface-inspector: #FAFAFB;
  --pdm-surface-grouped: rgb(0 0 0 / 0.025);
  --pdm-surface-control: #FFFFFF;
  --pdm-surface-glass: rgb(250 250 252 / 0.78);
  --pdm-surface-glass-solid: #FAFAFC;
  --pdm-glass-filter: blur(32px) saturate(180%);
  --pdm-surface-tray: rgb(252 252 252 / 0.55);
  --pdm-surface-tray-solid: #F9F9F9;
  --pdm-scrim: rgb(0 0 0 / 0.16);

  /* Interactive Fills */
  --pdm-fill-hover: rgb(0 0 0 / 0.04);
  --pdm-fill-pressed: rgb(0 0 0 / 0.07);
  --pdm-fill-control: rgb(0 0 0 / 0.05);
  --pdm-row-hover: rgb(0 0 0 / 0.035);
  --pdm-row-selected: rgb(0 113 227 / 0.10);
  --pdm-row-selected-hover: rgb(0 113 227 / 0.13);
  --pdm-row-selected-blurred: rgb(0 0 0 / 0.055);
  --pdm-side-hover: rgb(0 0 0 / 0.04);
  --pdm-side-selected: rgb(0 0 0 / 0.065);
  --pdm-caption-hover: rgb(0 0 0 / 0.0373);
  --pdm-caption-pressed: rgb(0 0 0 / 0.0241);
  --pdm-close-hover: #C42B1C;
  --pdm-close-pressed: rgb(196 43 28 / 0.9);

  /* Lines & Focus */
  --pdm-separator: rgb(0 0 0 / 0.075);
  --pdm-border: rgb(0 0 0 / 0.12);
  --pdm-border-strong: rgb(0 0 0 / 0.16);
  --pdm-ring-outer: transparent;
  --pdm-highlight: rgb(255 255 255 / 0);
  --pdm-highlight-glass: rgb(255 255 255 / 0);
  --pdm-focus: #0071E3;
  --pdm-scroll-thumb: rgb(0 0 0 / 0.22);

  /* Typography */
  --pdm-fg: #1D1D1F;
  --pdm-fg-secondary: #55555C;
  --pdm-fg-tertiary: #6E6E76;
  --pdm-fg-disabled: #A8A8AE;
  --pdm-on-accent: #FFFFFF;

  /* Semantic Accents */
  --pdm-accent: #007AFF;
  --pdm-accent-fill: #0071E3;
  --pdm-accent-fill-hover: #0077ED;
  --pdm-accent-fill-pressed: #0068D1;
  --pdm-accent-text: #0066CC;
  --pdm-accent-tint: rgb(0 122 255 / 0.10);
  --pdm-success: #1E9E4A;  --pdm-success-text: #157A38;  --pdm-success-tint: rgb(30 158 74 / 0.12);
  --pdm-warning: #C77700;  --pdm-warning-text: #9A5B00;  --pdm-warning-tint: rgb(199 119 0 / 0.12);
  --pdm-danger:  #E0352B;  --pdm-danger-text:  #C4261D;  --pdm-danger-tint:  rgb(224 53 43 / 0.10);
  --pdm-media:   #9B4FD9;  --pdm-media-text:   #8A3FC8;  --pdm-media-tint:   rgb(155 79 217 / 0.12);
  --pdm-torrent: #0E8FA6;  --pdm-torrent-text: #0B6E80;  --pdm-torrent-tint: rgb(14 143 166 / 0.12);
  --pdm-neutral: #8E8E95;  --pdm-neutral-tint: rgb(0 0 0 / 0.05);

  /* Segment Visualizer */
  --pdm-seg-track: rgb(0 0 0 / 0.075);
  --pdm-seg-done: #007AFF;
  --pdm-seg-reserved: rgb(0 122 255 / 0.28);
  --pdm-seg-head: #0047C2;
  --pdm-seg-head-glow: rgb(0 122 255 / 0);
  --pdm-seg-sheen: #5AA9FF;
  --pdm-seg-stalled: #C77700;
  --pdm-seg-stalled-reserved: rgb(199 119 0 / 0.26);
  --pdm-seg-paused: #8E8E95;
  --pdm-seg-failed: #E0352B;
  --pdm-seg-failed-track: rgb(224 53 43 / 0.12);
  --pdm-seg-complete: #1E9E4A;
  --pdm-seg-complete-flash: #34C759;
  --pdm-seg-mux: #9B4FD9;
  --pdm-seg-torrent: #0E8FA6;

  /* Elevation */
  --pdm-elev-control: 0 1px 2px rgb(0 0 0 / 0.10), 0 1px 1px rgb(0 0 0 / 0.04);
  --pdm-elev-card: 0 1px 2px rgb(0 0 0 / 0.05);
  --pdm-elev-popover: 0 4px 12px rgb(0 0 0 / 0.08), 0 16px 40px rgb(0 0 0 / 0.12);
  --pdm-elev-dialog: 0 8px 24px rgb(0 0 0 / 0.10), 0 32px 80px rgb(0 0 0 / 0.18);
  --pdm-elev-primary: inset 0 1px 0 rgb(255 255 255 / 0.16), 0 1px 2px rgb(0 0 0 / 0.14);

  /* Motion Durations */
  --pdm-dur-instant: 0ms;  --pdm-dur-hover: 60ms;  --pdm-dur-fast: 120ms;
  --pdm-dur-base: 180ms;   --pdm-dur-moderate: 240ms; --pdm-dur-slow: 320ms; --pdm-dur-slower: 420ms;
}

[data-theme="dark"] {
  color-scheme: dark;

  --pdm-frame-tint: rgb(255 255 255 / 0.035);
  --pdm-frame-fallback: #202020;
  --pdm-canvas: #1A1A1C;
  --pdm-surface-inspector: #1E1E20;
  --pdm-surface-grouped: rgb(255 255 255 / 0.035);
  --pdm-surface-control: rgb(255 255 255 / 0.06);
  --pdm-surface-glass: rgb(38 38 41 / 0.74);
  --pdm-surface-glass-solid: #2A2A2D;
  --pdm-glass-filter: blur(32px) saturate(150%);
  --pdm-surface-tray: rgb(44 44 44 / 0.55);
  --pdm-surface-tray-solid: #2C2C2C;
  --pdm-scrim: rgb(0 0 0 / 0.42);

  --pdm-fill-hover: rgb(255 255 255 / 0.06);
  --pdm-fill-pressed: rgb(255 255 255 / 0.09);
  --pdm-fill-control: rgb(255 255 255 / 0.07);
  --pdm-row-hover: rgb(255 255 255 / 0.04);
  --pdm-row-selected: rgb(10 132 255 / 0.20);
  --pdm-row-selected-hover: rgb(10 132 255 / 0.24);
  --pdm-row-selected-blurred: rgb(255 255 255 / 0.07);
  --pdm-side-hover: rgb(255 255 255 / 0.05);
  --pdm-side-selected: rgb(255 255 255 / 0.085);
  --pdm-caption-hover: rgb(255 255 255 / 0.0605);
  --pdm-caption-pressed: rgb(255 255 255 / 0.0419);

  --pdm-separator: rgb(255 255 255 / 0.075);
  --pdm-border: rgb(255 255 255 / 0.10);
  --pdm-border-strong: rgb(255 255 255 / 0.14);
  --pdm-ring-outer: rgb(0 0 0 / 0.55);
  --pdm-highlight: rgb(255 255 255 / 0.06);
  --pdm-highlight-glass: rgb(255 255 255 / 0.09);
  --pdm-focus: #409CFF;
  --pdm-scroll-thumb: rgb(255 255 255 / 0.22);

  --pdm-fg: #F5F5F7;
  --pdm-fg-secondary: #AEAEB5;
  --pdm-fg-tertiary: #8A8A92;
  --pdm-fg-disabled: #5A5A60;

  --pdm-accent: #0A84FF;
  --pdm-accent-fill: #0A74DA;
  --pdm-accent-fill-hover: #1A80E6;
  --pdm-accent-fill-pressed: #0966C0;
  --pdm-accent-text: #409CFF;
  --pdm-accent-tint: rgb(10 132 255 / 0.18);
  --pdm-success: #30D158;  --pdm-success-text: #32D74B;  --pdm-success-tint: rgb(48 209 88 / 0.16);
  --pdm-warning: #FF9F0A;  --pdm-warning-text: #FFB340;  --pdm-warning-tint: rgb(255 159 10 / 0.16);
  --pdm-danger:  #FF453A;  --pdm-danger-text:  #FF6961;  --pdm-danger-tint:  rgb(255 69 58 / 0.16);
  --pdm-media:   #BF5AF2;  --pdm-media-text:   #D08CF7;  --pdm-media-tint:   rgb(191 90 242 / 0.18);
  --pdm-torrent: #40C8E0;  --pdm-torrent-text: #5AD4EA;  --pdm-torrent-tint: rgb(64 200 224 / 0.16);
  --pdm-neutral: #7C7C84;  --pdm-neutral-tint: rgb(255 255 255 / 0.07);

  --pdm-seg-track: rgb(255 255 255 / 0.10);
  --pdm-seg-done: #0A84FF;
  --pdm-seg-reserved: rgb(10 132 255 / 0.34);
  --pdm-seg-head: #D6EAFF;
  --pdm-seg-head-glow: rgb(10 132 255 / 0.85);
  --pdm-seg-sheen: #5EB0FF;
  --pdm-seg-stalled: #FF9F0A;
  --pdm-seg-stalled-reserved: rgb(255 159 10 / 0.30);
  --pdm-seg-paused: #7C7C84;
  --pdm-seg-failed: #FF453A;
  --pdm-seg-failed-track: rgb(255 69 58 / 0.16);
  --pdm-seg-complete: #30D158;
  --pdm-seg-complete-flash: #6EE38A;
  --pdm-seg-mux: #BF5AF2;
  --pdm-seg-torrent: #40C8E0;

  --pdm-elev-control: 0 1px 2px rgb(0 0 0 / 0.35);
  --pdm-elev-card: 0 1px 2px rgb(0 0 0 / 0.30);
  --pdm-elev-popover: 0 0 0 1px rgb(0 0 0 / 0.55), 0 8px 24px rgb(0 0 0 / 0.36), 0 20px 48px rgb(0 0 0 / 0.30);
  --pdm-elev-dialog: 0 0 0 1px rgb(0 0 0 / 0.60), 0 12px 32px rgb(0 0 0 / 0.42), 0 40px 96px rgb(0 0 0 / 0.40);
}

@media (prefers-reduced-transparency: reduce) {
  :root:root { --pdm-surface-glass: var(--pdm-surface-glass-solid); --pdm-surface-tray: var(--pdm-surface-tray-solid); --pdm-glass-filter: none; }
}
:root:root[data-backdrop="solid"] {
  --pdm-surface-glass: var(--pdm-surface-glass-solid); --pdm-surface-tray: var(--pdm-surface-tray-solid); --pdm-glass-filter: none;
}
@media (prefers-reduced-motion: reduce) {
  :root:root { --pdm-dur-hover: 0ms; --pdm-dur-base: 0ms; --pdm-dur-moderate: 0ms; --pdm-dur-slow: 0ms; --pdm-dur-slower: 0ms; }
}

@theme {
  /* Reset Tailwind defaults — Serenity Rule S1 */
  --color-*: initial; --radius-*: initial; --shadow-*: initial; --ease-*: initial; --text-*: initial; --breakpoint-*: initial; --animate-*: initial;

  --spacing: 4px;
  --spacing-toolbar: 52px; --spacing-sidebar: 228px; --spacing-rail: 60px; --spacing-inspector: 340px;
  --spacing-row: 76px; --spacing-row-compact: 56px; --spacing-glyph: 36px; --spacing-caption: 46px; --spacing-control: 28px; --spacing-field: 32px;

  --breakpoint-sm: 760px; --breakpoint-md: 960px; --breakpoint-lg: 1080px; --breakpoint-xl: 1280px;

  --font-sans: "Segoe UI Variable Text", "Segoe UI Variable", -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", system-ui, sans-serif;
  --font-display: "Segoe UI Variable Display", "Segoe UI Variable", -apple-system, "SF Pro Display", "Segoe UI", system-ui, sans-serif;
  --font-small: "Segoe UI Variable Small", "Segoe UI Variable Text", -apple-system, "SF Pro Text", "Segoe UI", system-ui, sans-serif;
  --font-mono: "Cascadia Mono", "Cascadia Code", "SF Mono", ui-monospace, Consolas, monospace;
  --font-glyphs: "Segoe Fluent Icons", "Segoe MDL2 Assets";

  --text-display: 28px;   --text-display--line-height: 34px;   --text-display--font-weight: 600;   --text-display--letter-spacing: -0.02em;
  --text-title1: 20px;    --text-title1--line-height: 26px;    --text-title1--font-weight: 600;    --text-title1--letter-spacing: -0.012em;
  --text-title2: 17px;    --text-title2--line-height: 22px;    --text-title2--font-weight: 600;    --text-title2--letter-spacing: -0.008em;
  --text-title3: 15px;    --text-title3--line-height: 20px;    --text-title3--font-weight: 600;    --text-title3--letter-spacing: -0.004em;
  --text-row-title: 14px; --text-row-title--line-height: 20px; --text-row-title--font-weight: 500; --text-row-title--letter-spacing: -0.003em;
  --text-body: 13px;      --text-body--line-height: 18px;      --text-body--font-weight: 400;
  --text-meta: 12px;      --text-meta--line-height: 16px;      --text-meta--font-weight: 400;
  --text-value: 12px;     --text-value--line-height: 16px;     --text-value--font-weight: 500;
  --text-metric: 13px;    --text-metric--line-height: 16px;    --text-metric--font-weight: 600;
  --text-metric-lg: 15px; --text-metric-lg--line-height: 20px; --text-metric-lg--font-weight: 600;
  --text-metric-xl: 22px; --text-metric-xl--line-height: 26px; --text-metric-xl--font-weight: 600; --text-metric-xl--letter-spacing: -0.01em;
  --text-section: 11px;   --text-section--line-height: 14px;   --text-section--font-weight: 600;   --text-section--letter-spacing: 0.01em;
  --text-badge: 11px;     --text-badge--line-height: 14px;     --text-badge--font-weight: 600;     --text-badge--letter-spacing: 0.01em;
  --text-caption: 11px;   --text-caption--line-height: 14px;   --text-caption--font-weight: 400;   --text-caption--letter-spacing: 0.01em;
  --text-micro: 9px;      --text-micro--line-height: 10px;     --text-micro--font-weight: 700;     --text-micro--letter-spacing: 0.04em;
  --text-mono: 12px;      --text-mono--line-height: 16px;
  --text-mono-sm: 11px;   --text-mono-sm--line-height: 14px;

  --radius-xs: 4px; --radius-sm: 6px; --radius-md: 8px; --radius-lg: 10px; --radius-xl: 12px; --radius-2xl: 14px; --radius-3xl: 16px;

  --ease-out: cubic-bezier(0.16, 1, 0.3, 1);
  --ease-in: cubic-bezier(0.7, 0, 0.84, 0);
  --ease-in-out: cubic-bezier(0.65, 0, 0.35, 1);
  --ease-fluent: cubic-bezier(0, 0, 0, 1);
  --ease-spring: linear(0, 0.041 5%, 0.139 10%, 0.264 15%, 0.396 20%, 0.522 25%, 0.635 30%, 0.732 35%, 0.81 40%, 0.873 45%, 0.92 50%, 0.98 60%, 1.006 70%, 1.015 80%, 1.012 90%, 1);

  --animate-indeterminate: pdm-indeterminate 1600ms var(--ease-in-out) infinite;
  --animate-retry-pulse: pdm-retry-pulse 1600ms var(--ease-in-out) infinite;
  @keyframes pdm-indeterminate { 0% { transform: translateX(-100%); } 100% { transform: translateX(340%); } }
  @keyframes pdm-retry-pulse { 0%, 100% { opacity: 1; } 50% { opacity: 0.45; } }
}

@theme inline {
  --color-frame: var(--pdm-frame-tint); --color-frame-solid: var(--pdm-frame-fallback); --color-canvas: var(--pdm-canvas);
  --color-inspector: var(--pdm-surface-inspector); --color-grouped: var(--pdm-surface-grouped); --color-control: var(--pdm-surface-control);
  --color-glass: var(--pdm-surface-glass); --color-tray: var(--pdm-surface-tray); --color-scrim: var(--pdm-scrim);
  --color-fill-hover: var(--pdm-fill-hover); --color-fill-pressed: var(--pdm-fill-pressed); --color-fill-control: var(--pdm-fill-control);
  --color-row-hover: var(--pdm-row-hover); --color-row-selected: var(--pdm-row-selected); --color-row-selected-hover: var(--pdm-row-selected-hover); --color-row-selected-blurred: var(--pdm-row-selected-blurred);
  --color-side-hover: var(--pdm-side-hover); --color-side-selected: var(--pdm-side-selected);
  --color-caption-hover: var(--pdm-caption-hover); --color-caption-pressed: var(--pdm-caption-pressed); --color-close-hover: var(--pdm-close-hover); --color-close-pressed: var(--pdm-close-pressed);
  --color-separator: var(--pdm-separator); --color-border: var(--pdm-border); --color-border-strong: var(--pdm-border-strong); --color-focus: var(--pdm-focus);
  --color-fg: var(--pdm-fg); --color-fg-secondary: var(--pdm-fg-secondary); --color-fg-tertiary: var(--pdm-fg-tertiary); --color-fg-disabled: var(--pdm-fg-disabled); --color-on-accent: var(--pdm-on-accent); --color-white: #FFFFFF;
  --color-accent: var(--pdm-accent); --color-accent-fill: var(--pdm-accent-fill); --color-accent-fill-hover: var(--pdm-accent-fill-hover); --color-accent-fill-pressed: var(--pdm-accent-fill-pressed); --color-accent-text: var(--pdm-accent-text); --color-accent-tint: var(--pdm-accent-tint);
  --color-success: var(--pdm-success); --color-success-text: var(--pdm-success-text); --color-success-tint: var(--pdm-success-tint);
  --color-warning: var(--pdm-warning); --color-warning-text: var(--pdm-warning-text); --color-warning-tint: var(--pdm-warning-tint);
  --color-danger: var(--pdm-danger); --color-danger-text: var(--pdm-danger-text); --color-danger-tint: var(--pdm-danger-tint);
  --color-media: var(--pdm-media); --color-media-text: var(--pdm-media-text); --color-media-tint: var(--pdm-media-tint);
  --color-torrent: var(--pdm-torrent); --color-torrent-text: var(--pdm-torrent-text); --color-torrent-tint: var(--pdm-torrent-tint);
  --color-neutral: var(--pdm-neutral); --color-neutral-tint: var(--pdm-neutral-tint);
}

@utility metric           { font-variant-numeric: tabular-nums lining-nums; font-feature-settings: "tnum" 1, "lnum" 1; }
@utility glass            { background-color: var(--pdm-surface-glass); -webkit-backdrop-filter: var(--pdm-glass-filter); backdrop-filter: var(--pdm-glass-filter); border: 1px solid var(--pdm-border-strong); }
@utility elev-control     { box-shadow: var(--pdm-elev-control); }
@utility elev-card        { box-shadow: inset 0 1px 0 var(--pdm-highlight), var(--pdm-elev-card); }
@utility elev-popover     { box-shadow: inset 0 1px 0 var(--pdm-highlight-glass), var(--pdm-elev-popover); }
@utility elev-dialog      { box-shadow: inset 0 1px 0 var(--pdm-highlight-glass), var(--pdm-elev-dialog); }
@utility elev-primary     { box-shadow: var(--pdm-elev-primary); }
@utility scroll-quiet     { scrollbar-width: thin; scrollbar-color: var(--pdm-scroll-thumb) transparent; overscroll-behavior: contain; }
@utility squircle         { border-radius: 9px; @supports (corner-shape: squircle) { border-radius: 12px; corner-shape: squircle; } }
@utility hairline-t       { border-top: 1px solid var(--pdm-separator); }
@utility hairline-l       { border-left: 1px solid var(--pdm-separator); }
@utility hairline-b       { border-bottom: 1px solid var(--pdm-separator); }

@layer base {
  html, body { background: transparent; font-family: var(--font-sans); font-size: 13px; line-height: 18px; color: var(--pdm-fg); cursor: default; user-select: none; overscroll-behavior: none; text-rendering: optimizeLegibility; }
  html[data-backdrop="solid"] { background: var(--pdm-frame-fallback); }
  :focus { outline: none; }
  :focus-visible { outline: 2px solid var(--pdm-focus); outline-offset: 1px; }
  button { cursor: default; }
  a[href] { cursor: pointer; color: var(--pdm-accent-text); }
  img, svg { -webkit-user-drag: none; }
  input, textarea, [data-selectable] { user-select: text; }
  @media (forced-colors: active) {
    .glass { background: Canvas; backdrop-filter: none; border-color: CanvasText; }
    [data-badge] { border: 1px solid CanvasText; }
  }
}
```

---

## 7. Motion, 60fps Virtualization & LiveLayer Architecture

### 7.1 Motion Physics & Reduced Motion
- Hover fills `60ms` in / `120ms` out (`--ease-out`); Press `0ms`; Bar height `180ms`; Sidebar selection pill `320ms --ease-spring`; Sidebar/Inspector grid layout `240ms --ease-in-out`; New Download sheet `320ms --ease-spring` / `160ms --ease-in`; Tray flyout `200ms --ease-fluent`; Work-steal split `180ms --ease-out`.
- **`prefers-reduced-motion: reduce`:** All spatial transforms become instant; opacity crossfades capped at `120ms`; indeterminate probing becomes static 30% fill; completion snaps green without flash; sparklines step once/sec without horizontal slide; accurate write-head cursor extrapolation remains on.

### 7.2 Virtualization (`@tanstack/react-virtual`) & LiveLayer Split

```text
pdm-daemon (/api/v1/events WS over Named Pipe)
  └──► src-tauri Adapter (holds Bearer token; never exposes secrets to JS)
        └──► Tauri v2 ipc::Channel ──► TaskStore (Map<id, Row>, rev-guarded)
                                        ├─ Structural diffs (status, filename, selection) ─► React rows
                                        └─ LiveLayer (imperative singleton, zero React renders)
                                            ├─ Text writer @ 4 Hz (el.textContent on changed string)
                                            ├─ Single rAF Canvas scheduler (dirty/animating only; sleeps when idle)
                                            └─ 1 Hz SVG sparkline compositor scroll (translateX 0 -> -stepPx over 1000ms)
```

- **Flat DOM Budget:** Fixed `estimateSize` (`76px` or `56px`), `overscan: 8`, `contain: strict`, `transform: translateY(...)` → `< 1,200` DOM nodes whether viewing 10 or 100,000 tasks (paginated via keyset cursors from `GET /api/v1/tasks`).
- **Zero Forced Reflows:** Never read `offsetWidth`/`getBoundingClientRect` inside `rAF`; canvas backing sizes update strictly in `ResizeObserver` callbacks; theme colors cache from `getComputedStyle(html)` and invalidate on `data-theme` / `forced-colors` mutation.
- **Scoped Subscriptions (`protocol-and-ipc.md` §4.1):** Whenever virtualizer visible indices change (debounced `100ms`), `src-tauri` updates the WS `subscribe` frame with `rows` (`≤ 64`), `maps` (`≤ 16` visible active rows), `inspect` (`id | null`), and `hz` (`10` for main list, `20` when Inspector is open, `2` with `maps: []` for tray mini-popover).

### 7.3 CI Performance Budgets (WebView2 + CDP Tracing)
- `1,000` tasks (`20` active, `20` visible, `60 s` run): p95 frame `≤ 8 ms`, `0` long tasks `> 50 ms`, `0` forced reflows in `rAF`.
- Idle window (0 active tasks): `0` `rAF` callbacks/sec, `< 0.2%` CPU.
- Window closed: `0` WebView2 processes alive; `pdm-daemon.exe` Private Working Set `< 12 MiB`.

---

## 8. UI ↔ Daemon Data Contract Mapping (`protocol-and-ipc.md` v1 Alignment)

`apps/pdm-ui/src-tauri/` owns the Named Pipe HTTP/WS connection (`\\.\pipe\PDM\v1\<sid_hash>\<instance_nonce>`) and `Authorization: Bearer <token>`. React calls typed Tauri `invoke` commands backed directly by the frozen `/api/v1` endpoints:

| UI Surface / Action | Underlying Frozen `/api/v1` Contract (`protocol-and-ipc.md` §3 & §4) |
|---|---|
| Startup capabilities, Torrent slot & Daemon RSS | `GET /api/v1/health` → `capabilities[]` (`"bittorrent"`, `"http3"`, `"media.mux.mp4"`), `daemon_rss_bytes` (Private Working Set for sidebar `Healthy · 9.4 MB` indicator) |
| Sidebar counts, global speed pill, tray header | `GET /api/v1/stats` + WS `global.stats` (`total`, `active`, `queued`, `paused`, `completed`, `failed`, `media`, `torrents`, `by_category: { documents, video, audio, archives, software, images, other }`, `down_Bps`, `up_Bps`, `effective_limit_Bps`) |
| Virtualized list, sidebar filters, search | `GET /api/v1/tasks?status=...&category=...&is_media=...&kind=...&q=...&cursor=...` + WS `snapshot`, `task.created/updated/state_changed/completed/failed/removed`, `catalog.invalidated`; transient 429 backoff while `status === "running"` populates `Row.error` (`code: "RATE_LIMITED"`, `retryable: true`, `details: { upstream_status, retry_after_ms }`) and clears on recovery |
| Live row speed, ETA, protocol & connections (`4 Hz`) | WS `task.progress_batch` → `Progress { id, rev, done_bytes, total_bytes, speed_Bps, eta_ms, fraction_ppm, protocol, active_connections }` (also inherited by `Row` for the `[H3]` micro-badge & `8 connections · H2` line) |
| Live Dynamic Segment Visualizer (`10 Hz`) | WS `task.segment_map` → `{ id, rev, map }` (128-char Base64URL → `Uint8Array(96)`: 128 × 4-bit bins + 32 × 8-bit worker cursors) |
| Inspector Drawer & Sparkline (`20 Hz`) | `GET /api/v1/tasks/{id}` (`Detail`: `task`, `display_url`, `header_names` [max 8], `speed_limit_Bps`, `workers[]`, `media`, `history[60]`, `has_secrets`) + WS `task.inspector_tick` |
| Click-to-Reveal URL / Headers (`30 s` TTL) | `POST /api/v1/tasks/{id}/sensitive` (`{ fields: ["url", "headers"] }`, handles `410 SECRET_EXPIRED`) |
| New Download Probe & Create (incl. per-task limit) | `POST /api/v1/probe` → `Info` (incl. `media.tracks[]` with `label`/`hdr`, `media.variants[]`, `suggested_category`, `suggested_path`); `POST /api/v1/tasks` or `POST /api/v1/tasks/media` (`Idempotency-Key`, accepts `speed_limit_Bps`) |
| Row / Bulk Lifecycle, Per-Task Limit & Refresh Link | `PATCH /tasks/{id}` (`priority`, `category`, `max_connections`, `speed_limit_Bps`), `POST /tasks/{id}/{pause,resume,cancel,retry,refresh-source}`, `DELETE /tasks/{id}?delete_file=...` (`Idempotency-Key` + `If-Match: "<rev>"`), `POST /api/v1/tasks/batch` |
| Open File / Show in Explorer | `POST /api/v1/tasks/{id}/open`, `POST /api/v1/tasks/{id}/reveal` (daemon-verified `final_path` only) |
| Rules, Categories, Limits & Settings | `GET/PUT /api/v1/rules`, `GET/PATCH /api/v1/settings` (`If-Match: "<rev>"`) |
| Explicit Daemon Shutdown (`close_to_tray: false`) | `POST /api/v1/shutdown` (`Idempotency-Key` → `202 { draining: true }`), invoked before `pdm-ui.exe` exits when `close_to_tray === false` |

---

## 9. Phase 2 Pixel & Accessibility QA Sign-Off Checklist

- [ ] Mica renders on sidebar + toolbar when focused; unfocused/solid fallback seamlessly matches `#F3F3F3` / `#202020`.
- [ ] Windows Transparency Effects off → `data-backdrop="solid"` within `1 s`; zero blur filters active.
- [ ] Hovering maximize triggers Windows 11 Snap Layouts at 100%, 150%, and 200% scaling; close hover is `#C42B1C` clipped cleanly by DWM window rounding.
- [ ] Zero white flash on launch, theme switch, or tray popover open; closing main window terminates `pdm-ui.exe` and all WebView2 child processes (`0 B` idle).
- [ ] `1px` hairlines snap crisply at 125% and 175% DPI scaling.
- [ ] Filenames middle-truncate preserving extension in Comfortable, Compact, and Tray rows.
- [ ] Speed, ETA, percent, and byte columns exhibit `0 px` horizontal jitter over a `60 s` 20-download run; percent never shows `100%` before `completed`.
- [ ] Segment Visualizer renders `128`-bin coverage, `destination-out` seams between active workers, `180ms` work-steal split transitions, `0ms` green completion snap + `2 s` hold fade, and glow **only** on hover/selection/Inspector (S8).
- [ ] `pnpm test:contrast` passes WCAG AA (`≥ 4.5:1` text, `≥ 3:1` graphics) for every Light & Dark token pair in `tokens.css`; Windows Contrast Themes (Aquatic, Desert, Night Sky) verified.
- [ ] All performance budgets in §7.3 pass in CI WebView2 profiling.
