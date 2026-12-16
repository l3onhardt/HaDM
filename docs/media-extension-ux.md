# PDM Browser Extension — Media Sniffer & Download Interception UX Specification (v1)

> **Status:** Phase 1 UX Freeze (Ready for Phase 2 Parallel Extension Implementation)  
> **Applies to:** `extensions/pdm-browser` (Chromium MV3, TypeScript, Vanilla Shadow DOM), `crates/pdm-native-host`, `pdm-daemon` (`/api/v1/native`)  
> **Co-Design Attribution:** Co-designed and refined directly with **Claude Code CLI (`bigcode-claude/claude-opus-5-5:high[1m]`)**, and contract-reconciled against [design-system.md](design-system.md), [protocol-and-ipc.md](protocol-and-ipc.md), and [idm-analysis.md](idm-analysis.md).  
> **Browser Floor:** Chrome / Edge / Brave ≥ 120. Newer CSS/platform APIs (CSS Anchor Positioning, `interpolate-size`, DNR response-header matching) are progressive enhancements with defined fallbacks.

**Normative Language:** **MUST**, **SHOULD**, and **MAY** follow RFC 2119. Tunable numeric defaults live in `extensions/pdm-browser/src/config/defaults.ts` and are never hard-coded at call sites. If any wire field name ever diverges between this UX spec and [protocol-and-ipc.md](protocol-and-ipc.md), `protocol-and-ipc.md` is authoritative.

---

## 0. Key Co-Design Refinements & Spec Deltas (Claude Opus 5.5 High + IPC Reconciliation)

During co-design with **Claude Opus 5.5 High** and cross-checking against `idm-analysis.md` and `protocol-and-ipc.md`, ten subtle design/platform pitfalls were caught early and resolved into binding rules:

| # | Naive Assumption | Problem Discovered | Binding PDM v1 Specification |
|---|---|---|---|
| **D1** | Native host ID named `pdm-native-host` | Chrome Native Messaging host *names* allow only lowercase alphanumerics, `_`, and `.` (hyphens fail registration). | Native host name is **`com.pdm.native_host`** (executable `pdm-native-host.exe`), registered under `HKCU\Software\{Google\Chrome,Microsoft\Edge,Chromium}\NativeMessagingHosts\com.pdm.native_host`. |
| **D2** | Floating pill "auto-harmonizes" by sampling video frames | Cross-origin video frames taint `<canvas>`, making pixel sampling unreliable and CPU-expensive. | Over `<video>`, the pill **always** uses dark Apple vibrancy (`rgba(30, 30, 32, 0.58)` + `blur(18px) saturate(180%)`). Light glass is used only for off-video surfaces (page toasts on light themes, popup). |
| **D3** | MAIN-world `fetch`/`XHR` hook sees all manifests | Players like `hls.js` and Shaka fetch manifests from **Web Workers**, which MAIN-world patches cannot intercept. | **Two-channel sniffing:** MAIN-world body peek (`#EXTM3U` / `<MPD`) **plus** Service Worker passive `webRequest` header classification. When `manifest_body` is absent (`null`), `pdm-daemon` fetches the manifest using the captured auth context (`cookies`, `headers`, `referer`). |
| **D4** | Correlate `Alt`-click bypass with `downloads.onCreated` via `tabId` | Chrome's `DownloadItem` has **no `tabId`**. | Correlate by exact `item.url === gesture.href`, then `webRequest.onBeforeRedirect` redirect chain, then single pending gesture matching `item.referrer` within a `1500 ms` TTL (§4.3). |
| **D5** | Interception can be 100% "zero-flicker" | Chrome MV3 cannot suppress the download bubble on *captured* downloads while `onDeterminingFilename` resolves. | **Alt-bypass** is truly zero-flicker (we never pause/cancel). **Capture** pauses immediately in `onCreated`, holds `onDeterminingFilename`, executes the crash-safe two-phase handoff, and cancels within budget—suppressing Save-As dialogs completely (a brief 100–300 ms Chrome bubble flash is a documented Chrome MV3 limitation). |
| **D6** | `Alt+Shift+D` / `Alt+Shift+P` shortcuts on Windows | Windows uses **Left Alt+Shift** to cycle input languages when multiple keyboard layouts are installed. | Keep defaults (a third key usually suppresses OS switching) and surface a one-click `chrome://extensions/shortcuts` rebind link in onboarding + QA item Q-14. |
| **D7** | Load custom fonts or icons from extension assets inside Shadow DOM | `@font-face` inside a shadow root is ignored in Chromium, and `web_accessible_resources` creates an extension-fingerprinting surface. | **System font stack only** (`Segoe UI Variable Text` / `SF Pro Text`), inline SVG path builders via `createElementNS`, and **zero `web_accessible_resources`**. |
| **D8** | Top-layer `popover="manual"` stays above fullscreen automatically | Entering fullscreen pushes `document.fullscreenElement` *above* an already-open top-layer popover. | On `fullscreenchange`, call `host.hidePopover(); host.showPopover();` to re-promote the pill above the fullscreen video (§2.1.4). |
| **D9** | Native Messaging inline manifest cap vs. JSON envelope overhead | A `512 KiB` `manifest_body` plus JSON envelope and `\n` escaping exceeds a `512 KiB` frame cap and gets rejected; Chrome also caps host → ext at 1 MB. | Lock asymmetric frame caps: **`ext → host` = `1 MiB` (`1,048,576` B)**, **`host → ext` = `512 KiB` (`524,288` B)**, and **`manifest_body` = `384 KiB` (`393,216` chars)**. If raw manifest exceeds `384 KiB` or serialized frame exceeds `1 MiB`, send `manifest_body: null` so `pdm-daemon` fetches directly with captured auth context. |
| **D10** | Direct download cancel, connected UI launch, & least-privilege popup feed | Cancelling a Chrome download before `pdm-daemon` durably persists it risks data loss on crash; using `pdm://` while connected triggers Chrome external-protocol prompts and leaks URLs on CLI; exposing arbitrary desktop tasks violates `/api/v1/native` least privilege. | Interception uses the **Two-Phase Handoff** (`downloads.pause` → `intercept.download` → `downloads.cancel` + `erase` → `intercept.commit` / `intercept.abort`). Direct/batch/force-capture links use `download.create`; connected navigation uses `ui.open` (reserving `pdm://launch` & `pdm://repair-browser-integration` strictly for offline/broken-host recovery). The v1 popup's "Sent from browser" list tracks session-dispatched `task_id`s locally without reading arbitrary desktop tasks (§3.1). |

---

## 1. Why IDM's Browser Overlay Fails & PDM's Core UX Principles

### 1.1 Empirical Baseline Autopsy (`idm-analysis.md` — IDM v6.43b18)

| IDM Behavior (v6.43b18) | Root Cause | User-Visible Damage | PDM Answer |
|---|---|---|---|
| Floating "Download this video" bar is a **Win32 HWND** (`idmbrbtn64.dll`) positioned by IPC screen-coordinate streaming + `40–150 px` toolbar guesses | Overlay lives outside the browser compositor | Scroll lag, mixed-DPI drift, floats above other apps & context menus, z-order bugs | In-document **closed Shadow DOM** host in the CSS **top layer** (`popover="manual"`), anchored in CSS pixels via CSS Anchor Positioning / `ResizeObserver` (§2.1). |
| Fixed offset on video edge | Blind to player chrome | Covers YouTube/Vimeo/Bilibili buttons, scrubber, and captions | Collision-aware 6-slot placement, site profiles, per-domain drag memory, and **bottom 25% of video is strictly forbidden** (§2.4). |
| Spawns bars on every `<video>` and media request | Weak relevance gating | Duplicate bars on ads, muted feed autoplays, and tiny thumbnails | Multi-stage relevance pipeline (§1.3) + **at most one pill per frame**, attached only to the active video (§2.9). |
| Flat list of variant & segment URLs | No unified manifest presentation model | Duplicate master/media playlists, raw `.ts`/`.m4s` fragments, clutter | `MediaItem` model: one pill per video, variants collapsed into max 6 sorted quality tiers, alternates tucked behind `All formats (n)`. |
| Mutates HTTP requests (`Accept: application/vnd.t1c.*`) | Active header correlation hack | Breaks strict CORS preflights and CDN WAF rules | **Zero request mutation.** Passive MV3 `world: "MAIN"` response peek + passive `webRequest` observation (§1.3.2). |
| Re-fetches signed manifest URLs out-of-band | Passes URL only | Fails with `403`/`410` on short-lived single-use CDN tokens | Ships **`manifest_body`** inline (≤ 384 KiB) in `media.probe` and `media.download` (§7.3). |
| Fails silently or writes unplayable garbage on DRM | No EME / `ContentProtection` UX | Wasted bandwidth and broken files | Transparent, calm **`Protected (DRM)`** disabled badge citing Widevine / PlayReady / FairPlay (§1.3.6). |
| 2008-era `defexclist.txt` (~50% obsolete sites) | Static unpruned blocklist | Hijacks component updates, Widevine CDM, Overleaf PDFs, UI chimes | `Sec-Fetch-Dest`-aware gating + `< 256 KB` audio chime filter + clean modern exclusion rules synced from `pdm-daemon` (§4.2). |
| Opaque bright skin + oversized HWND hit region | Legacy Win32 bitmap chrome | Glare on dark sites; steals clicks near video corners | Dark glass vibrancy matching `design-system.md`; hit area equals the exact painted pill (`30 × 30 px` when ghosted; wrapper `pointer-events: none`). |
| Mouse-only | No ARIA or focus model | Unusable with keyboard or screen readers | Full ARIA `menu`/`menuitem`, focus trapping, keyboard shortcuts, `forced-colors`, and `prefers-reduced-motion` (§2.10, §5). |

### 1.2 Core UX Principles (Binding)

1. **Calm by default.** The pill appears only on clear user intent (hover, active playback, shortcut) and recedes to a quiet 25%-opacity dot or hides in fullscreen. Nothing pulses, bounces, or nags.
2. **One video, one pill, one decision.** Multiple manifests/variants collapse into clean quality tiers sorted best-first; alternates remain accessible behind a disclosure.
3. **Never steal a click.** Zero invisible hit-box padding outside the painted pill; no auto-opening popovers; the bottom 25% of every video (scrubber + subtitles) is permanently off-limits.
4. **Observe, never mutate.** Zero HTTP header injection; zero page DOM mutation beyond an optional reverted `anchor-name` property; never block page event handlers except on explicit `Shift+Alt` force-capture.
5. **Tell the truth.** Exact sizes when authoritative, `≈` when estimated from bitrate × duration, `Live` when unbounded, `Protected (DRM)` when encrypted with EME/CENC/FairPlay, and human copy for every error code.
6. **Every automation is reversible in one click.** Every interception toast offers `Use Chrome`; every pill dismissal offers `Undo`; every per-site override is transparently toggled in the popup.
7. **Graceful degradation.** If `pdm-daemon` is offline, Chrome downloads normally without friction and the UI explains how to start PDM in one click.

### 1.3 Relevance & Noise-Suppression Pipeline

```text
SW passive webRequest ───┐
MAIN-world body peek ────┼─► Candidate ─► Gate 1: Scheme/Type ─► Gate 2: Ad/Tracker ─► Gate 3: Size/Duration
<video>/<audio> events ──┤                                                                      │
EME hook (MAIN world) ───┘                                                                      ▼
                                     MediaItem Store ◄─ Dedup & Tier Collapse ◄─ Classify (HLS/DASH/Direct/DRM)
                                           │
                       ┌───────────────────┴───────────────────┐
                       ▼                                       ▼
          Element Gate (Floating Pill)               Toolbar Popup List (always, if non-ad)
```

#### 1.3.1 Element Gates (Floating Pill Eligibility)

All conditions MUST hold for a `<video>` element to host the floating pill:

| Gate | Rule *(tunable)* | Rationale |
|---|---|---|
| Rendered size | `getBoundingClientRect()` ≥ **240 × 160** CSS px | Filters thumbnails, avatars, and hover preview cards |
| Visibility | `IntersectionObserver` ratio ≥ **0.5**, not `visibility: hidden`, computed `opacity ≥ 0.1` on element and player root | Ignores off-screen and hidden preloaded players |
| Duration | `duration ≥ 15 s`, OR `duration === Infinity` (live), OR duration unknown with a bound manifest | Filters ad bumpers and short GIF-like hero loops |
| Ad state | Not inside a known ad container (`.ad-showing`, `.ima-ad-container`, IAB ad iframes) and no VAST/VMAP response in the last `3 s` for this frame | Suppresses pre-roll/mid-roll ads |
| Muted autoplay | If `muted && autoplay` and no trusted user interaction occurred on the element, pill appears **only on hover** (never on detection alone) | Keeps X/Reddit/LinkedIn feeds completely serene |
| Downloadable / DRM state | At least one non-DRM bound stream, OR DRM-only (which renders `Protected` on hover only, never ghosts) | Avoids empty pills |
| User preference | Global `pillMode !== 'toolbar-only'`, site override `pill !== 'off'`, and `media_key` not session-dismissed | Respects user quiet preferences |

`<audio>` elements never spawn a floating pill; their streams surface in the toolbar popup and as Audio rows inside a video's popover.

#### 1.3.2 Two-Channel Network Classification

The Service Worker passively observes `webRequest.onBeforeRequest` (`requestBody`), `onSendHeaders` (`requestHeaders`, `extraHeaders`), `onHeadersReceived` (`responseHeaders`, `extraHeaders`), and `onBeforeRedirect`.

| Signal | Classification |
|---|---|
| `type === "media"` (`Sec-Fetch-Dest: video \| audio`) with `Content-Type: video/* \| audio/*` | Progressive media candidate |
| `Content-Type` ∈ `{application/vnd.apple.mpegurl, application/x-mpegurl, audio/mpegurl}` | HLS manifest candidate |
| `Content-Type: application/dash+xml` | DASH manifest candidate |
| `type === "xmlhttprequest"` (`Sec-Fetch-Dest: empty`) with generic MIME (`text/plain`, `application/octet-stream`, none) | **Never a candidate on headers alone.** Promoted only if MAIN-world peek matches `#EXTM3U` / `<MPD`, or URL path ends in `.m3u8` / `.mpd`. |
| `.ts`, `.m4s`, `.cmfv`, `.cmfa`, `init.mp4`, or `Range` requests to an already-bound URL | **Never standalone candidates.** Used solely to bind active variant / track freshness. |
| `audio/*` with `Content-Length < 256 KB` and no `Content-Disposition: attachment` | Suppressed (web app chimes, chat notifications) |
| `text/vtt`, `application/ttml+xml` | Subtitle track hint attached to parent `MediaItem` |

**MAIN-World Body Peek** (`manifest.json` `"world": "MAIN"`, `"run_at": "document_start"`, `"all_frames": true`, `"match_origin_as_fallback": true`):
- Wraps `window.fetch` and `XMLHttpRequest` **without mutating headers, URLs, or request options**.
- On plausible response: `response.clone()` → read first chunk via `body.getReader()`. If leading bytes (after UTF-8 BOM/whitespace) match `#EXTM3U` or first `1 KiB` contains `<MPD`, read up to **`384 KiB`** (`393,216` bytes, leaving headroom for JSON escaping inside the `1 MiB` ext → host Native Messaging frame cap); otherwise call `reader.cancel()` immediately. If the manifest exceeds `384 KiB` or the serialized JSON frame would exceed `1 MiB`, omit `manifest_body` (`null`) so `pdm-daemon` fetches directly using captured auth headers/cookies.
- Posts metadata + inline text to the isolated content script via a private `MessageChannel` transferred at `document_start`. Isolated script & Service Worker treat MAIN-world data as untrusted hints (strict `http:`/`https:` scheme check, size cap, re-validation).
- **EME Probe:** Passively wraps `navigator.requestMediaKeySystemAccess` and `HTMLMediaElement.prototype.setMediaKeys` to record key system (`com.widevine.alpha`, `com.microsoft.playready`, `com.apple.fps`) and target `<video>` element without blocking or altering calls.
- **Web Worker Fallback (D3):** If `webRequest` detects an HLS/DASH manifest with no MAIN-world body within `500 ms` (e.g., `hls.js` / Shaka worker fetch), `manifest_body` is sent as `null` and `pdm-daemon` fetches the manifest using the captured cookies/headers.

#### 1.3.3 Ad, Tracker & Beacon Filtering

- **Curated Video-Ad Host List (bundled static data):** IMA SDK (`imasdk.googleapis.com`), `doubleclick.net`, `googlesyndication.com`, `adservice.*`, SpotX/FreeWheel/Innovid/Teads/Vidazoo-class ad CDNs, plus a vetted ~200-entry video-ad EasyList subset.
- **VAST/VMAP Window:** Any response whose leading `1 KiB` contains `<VAST` or `<vmap:VMAP` flags `ad_window = now + 3000 ms` for that frame; streams first observed inside the window receive `ad_score += 0.6`.
- **Beacons:** `ping`, `csp_report`, `beacon`, `Content-Length < 2 KB`, and `1×1` images are dropped immediately.
- **Suppression Rule:** Streams with `ad_score ≥ 0.5` never appear in pills or the popup (kept 30 s in Service Worker debug ring for DevTools inspection).

#### 1.3.4 Deduplication, Merging & Element Binding

```text
media_key = sha1(kind + "|" + normalize(url_identity) + "|" + frame_origin)
normalize(): lowercase host; strip fragment; strip volatile signing/tracking query params:
  expires, exp, e, sig, signature, Signature, token, hdnts, hdntl, Policy,
  Key-Pair-Id, X-Amz-*, se, sp, sv, sr, st, rn, rbuf, range, _, t, ts, cb, nonce
```

| Scenario | Deduplication Rule |
|---|---|
| HLS master playlist + subsequent media variant playlists | Variant playlists whose resolved URI ∈ master's variants attach as `active_variant` on the master's `MediaItem` (**no duplicate item**). |
| HLS media playlist with no master within `2 s` | Standalone single-tier `MediaItem`. |
| HLS/DASH manifest refresh (live window or token rotation) | Same `media_key` → updates inline `manifest_body` and capture timestamp in place. |
| DASH `.mpd` with multiple `Representation` / `Period` elements | Single `MediaItem`; SCTE-35 / ad-host `Period`s excluded; `Representation`s map into sorted tiers. |
| Same `<video>` exposing both HLS and DASH | Merged when bound to the same `<video>` and durations match within `±1 s`. |
| Progressive video with multiple `206 Range` requests | Collapsed into one `MediaItem` by normalized URL. |

**Tier Collapse:** At most **6 rows** show by default in the popover (best per resolution tier + best audio-only). Tier key = `(short_side_class, fps_bucket[<50 | ≥50], hdr, downloadable)`. Non-winning alternates collapse under **`All formats (n)`**.

**`<video>` Binding Priority** (handles MSE `blob:` `currentSrc`):
1. Exact `src` / `currentSrc` URL match (progressive).
2. EME `setMediaKeys` element target (DRM).
3. Manifest observed in same frame within `±3 s` of `loadstart` / `emptied` while only one eligible video exists in the frame.
4. Segment request cadence correlated with `timeupdate` on the sole playing eligible video.

Bindings carry `confidence ∈ [0, 1]`. Floating pills require `confidence ≥ 0.6`; lower-confidence and unbound items remain accessible in the toolbar popup.

#### 1.3.5 Minimum Popup Relevance
The toolbar popup lists all non-ad items across all frames of the active tab (including closed shadow roots and cross-origin iframes) that pass:
- Progressive: `size_bytes ≥ 1 MB` or unknown.
- Manifests: `duration_ms ≥ 15_000` or unknown or live.

#### 1.3.6 DRM Classification & Transparency

| Signal | `encryption` (`protocol-and-ipc.md`) | `drm_scheme` | Downloadable | UI Representation |
|---|---|---|---|---|
| HLS `#EXT-X-KEY:METHOD=AES-128` | `aes128` | `null` | Yes | Neutral `AES-128` chip ("Encrypted · PDM decrypts with the page's key") |
| HLS `METHOD=SAMPLE-AES` / FairPlay (`com.apple.streamingkeydelivery`) | `drm` | `fairplay` / `sample_aes` | No | `Protected (DRM)` disabled row |
| HLS/DASH Widevine (`urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed`) | `drm` | `widevine` | No | `Protected (DRM)` disabled row |
| DASH PlayReady (`urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95`) | `drm` | `playready` | No | `Protected (DRM)` disabled row |
| DASH `mp4protection:2011` without clear key / EME `setMediaKeys` | `drm` | `unknown` / key system | No | `Protected (DRM)` disabled row |

PDM never attempts DRM circumvention and states protection plainly, once, without alarmist styling (§2.8.5).

---

## 2. Floating Media Sniffer Pill (In-Page Content Script UI)

### 2.1 Rendering Architecture & Isolation

#### 2.1.1 Closed Shadow DOM Host & Hardening
```ts
const host = document.createElement('pdm-sniffer');   // custom tag immune to generic page div selectors
const root = host.attachShadow({ mode: 'closed', delegatesFocus: false });
root.adoptedStyleSheets = [pillSheet];               // Constructable Stylesheet: bypasses page CSP style-src
```
- Mounted directly on `document.documentElement` (avoiding `body { transform }` containing-block bugs).
- Hardened via CSSOM `style.setProperty(k, v, 'important')` (never `setAttribute('style')`, which strict CSP can block):
  `all: initial; position: fixed; inset: auto; margin: 0; padding: 0; border: 0; background: transparent; overflow: visible; display: block; width: auto; height: auto; z-index: 2147483647; contain: layout style; pointer-events: none; color: initial; font-size: 16px;`
- **Zero `innerHTML`:** All nodes constructed via `document.createElement` / `textContent` / `createElementNS(SVG_NS, ...)` — immune to page-title XSS and Trusted Types policies.
- **Zero `web_accessible_resources`:** Prevents page-side extension fingerprinting.
- **Self-healing guard:** A `MutationObserver` on `documentElement` (`childList` only) re-appends `host` if a hostile script removes it, capped at `3×/min` to prevent infinite mutation loops.

#### 2.1.2 Top-Layer Promotion
```ts
if ('popover' in HTMLElement.prototype) {
  host.popover = 'manual';   // NEVER "auto" — must not dismiss host page popovers or menus
  host.showPopover();
} // fallback: position: fixed + z-index: 2147483647
```

#### 2.1.3 Anchoring Strategies (Selection Order: A → B → C)

| Strategy | Condition | Mechanism | Scroll Behavior |
|---|---|---|---|
| **A: CSS Anchor Positioning** | `CSS.supports('anchor-name: --a')` (Chrome ≥ 125) and `<video>` has no existing `anchor-name` | Temporarily sets `video.style.setProperty('anchor-name', '--pdm-v-<n>')` (reverted on detach); pill binds `position-anchor`, `anchor(top/right/left)`, and `position-visibility: anchors-visible`. | Driven natively by Blink layout engine — **0 px scroll drift**, zero per-frame JS. |
| **B: rAF-Tracked Fixed** | Anchor positioning unavailable or occupied | `ResizeObserver` + `IntersectionObserver` + passive capture `scroll` listener; writes `transform: translate3d(...)` in `rAF`. | **Honestly hides (`opacity: 0`) during active scroll** and fades back in `150 ms` after scroll settles (no visible trail). |
| **C: In-Player / Fullscreen Fallback** | Transformed/filtered ancestor misaligning > 2 px or no `popover` API | Same as B; temporarily re-parents into `fullscreenElement` if top-layer unavailable. | Same as B. |

#### 2.1.4 Fullscreen & Picture-in-Picture
- On `fullscreenchange`: if `document.fullscreenElement` is or contains the video, execute `host.hidePopover(); host.showPopover();` so the pill re-enters the top layer *above* the fullscreen video (D8).
- On `enterpictureinpicture`: hide the pill cleanly (toolbar popup remains active).

#### 2.1.5 Embedded iframes
The content script runs in all frames (`all_frames: true`). The pill mounts inside the frame owning `<video>` so cross-origin embeds (Vimeo, JW Player, Brightcove) work seamlessly. If the frame viewport is `< 300 × 220 CSS px`, clicking the pill asks the Service Worker to open the toolbar popup (or falls back to a compact `240 px`-wide scrollable popover).

#### 2.1.6 Content Script Performance Budgets
- Total content script bundle (isolated + MAIN): **≤ 35 KB gzip** (zero React/framework overhead — vanilla TypeScript + 2 KB state machine).
- Pages with zero `<video>`: **0 rAF loops, 0 observers** (only capture-phase `loadedmetadata`/`play`/`playing` listeners on `document` and passive MAIN-world hooks).
- First pill paint after eligibility: **≤ 16 ms**; DOM construction **≤ 4 ms**.
- Hover hit-testing: single rAF-throttled passive `pointermove` on `window` testing cached eligible video rects (works cleanly even when player `<div>` overlays sit above `<video>`).

### 2.2 Shadow DOM Design Tokens (Synced with `design-system.md`)

```css
:host {
  /* System typography only (D7) — synced with design-system.md §3 */
  --pdm-font: "Segoe UI Variable Text", "Segoe UI Variable", -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", system-ui, sans-serif;
  --pdm-font-display: "Segoe UI Variable Display", "Segoe UI Variable", -apple-system, "SF Pro Display", "Segoe UI", system-ui, sans-serif;
  --pdm-type-caption: 600 10px/12px var(--pdm-font);       /* resolution / protocol badges */
  --pdm-type-footnote: 400 11px/14px var(--pdm-font);      /* secondary metadata */
  --pdm-type-subhead: 600 12px/16px var(--pdm-font);       /* pill label */
  --pdm-type-body: 400 13px/18px var(--pdm-font);          /* popover row primary */
  --pdm-type-headline: 600 13px/18px var(--pdm-font-display);

  /* Dark Apple vibrancy: DEFAULT for all video-anchored surfaces (D2) */
  --pdm-glass-bg: rgba(30, 30, 32, 0.58);
  --pdm-glass-bg-strong: rgba(36, 36, 38, 0.74);           /* popover: >=4.5:1 legibility over white frames */
  --pdm-glass-bg-solid: rgb(38, 38, 40);                   /* reduced-transparency fallback */
  --pdm-glass-filter: blur(18px) saturate(180%);
  --pdm-glass-border: 1px solid rgba(255, 255, 255, 0.14);
  --pdm-glass-highlight: inset 0 0.5px 0 rgba(255, 255, 255, 0.10);
  --pdm-shadow-pill: 0 1px 2px rgba(0, 0, 0, 0.20), 0 6px 18px rgba(0, 0, 0, 0.28);
  --pdm-shadow-pill-drag: 0 2px 4px rgba(0, 0, 0, 0.24), 0 14px 32px rgba(0, 0, 0, 0.38);
  --pdm-shadow-popover: 0 2px 6px rgba(0, 0, 0, 0.18), 0 18px 48px rgba(0, 0, 0, 0.42);

  --pdm-label: rgba(255, 255, 255, 0.92);
  --pdm-label-2: rgba(235, 235, 245, 0.66);
  --pdm-label-3: rgba(235, 235, 245, 0.42);
  --pdm-fill-hover: rgba(255, 255, 255, 0.08);
  --pdm-fill-pressed: rgba(255, 255, 255, 0.14);
  --pdm-fill-badge: rgba(255, 255, 255, 0.16);
  --pdm-separator: rgba(255, 255, 255, 0.10);

  /* Semantic tokens synced with design-system.md §2.5 */
  --pdm-accent: #0A84FF;
  --pdm-accent-fill: #0A74DA;                              /* text-bearing accent fill >=4.5:1 */
  --pdm-accent-hover: #409CFF;
  --pdm-success: #30D158;
  --pdm-warning: #FF9F0A;
  --pdm-danger: #FF453A;
  --pdm-media: #BF5AF2;

  /* Geometry (4px grid) */
  --pdm-pill-h: 30px;      --pdm-pill-r: 15px;
  --pdm-pop-r: 14px;       --pdm-row-r: 9px;      --pdm-badge-r: 5px;
  --pdm-inset: 12px;       --pdm-gap: 6px;

  /* Motion (matched to design-system.md §7) */
  --pdm-ease-out: cubic-bezier(0.22, 1, 0.36, 1);
  --pdm-ease-in: cubic-bezier(0.4, 0, 1, 1);
  --pdm-ease-inout: cubic-bezier(0.45, 0, 0.2, 1);
  --pdm-spring: linear(0, 0.157 4%, 0.438 9%, 0.66 14%, 0.815 19%, 0.913 24%,
                       0.97 29.5%, 1.003 35%, 1.017 41%, 1.019 47%, 1.012 57%, 1.004 70%, 1);
  --pdm-dur-micro: 80ms;   --pdm-dur-fast: 120ms; --pdm-dur-base: 180ms;
  --pdm-dur-pop: 280ms;    --pdm-dur-recede: 400ms;
}

/* Light glass: used ONLY on off-video surfaces (page toast on light theme) */
:host([data-surface="light"]) {
  --pdm-glass-bg: rgba(250, 250, 252, 0.78);
  --pdm-glass-bg-strong: rgba(250, 250, 252, 0.86);
  --pdm-glass-bg-solid: #FAFAFC;
  --pdm-glass-border: 1px solid rgba(0, 0, 0, 0.10);
  --pdm-glass-highlight: inset 0 0.5px 0 rgba(255, 255, 255, 0.65);
  --pdm-label: #1D1D1F;    --pdm-label-2: #55555C; --pdm-label-3: #6E6E76;
  --pdm-fill-hover: rgba(0, 0, 0, 0.04); --pdm-fill-pressed: rgba(0, 0, 0, 0.08);
  --pdm-fill-badge: rgba(0, 0, 0, 0.06); --pdm-separator: rgba(0, 0, 0, 0.08);
  --pdm-accent: #007AFF;   --pdm-accent-fill: #0071E3;
  --pdm-success: #1E9E4A;  --pdm-warning: #C77700; --pdm-danger: #E0352B;
}

@supports not (backdrop-filter: blur(1px)) { :host { --pdm-glass-bg: var(--pdm-glass-bg-solid); } }
@media (prefers-reduced-transparency: reduce) {
  :host { --pdm-glass-bg: var(--pdm-glass-bg-solid); --pdm-glass-bg-strong: var(--pdm-glass-bg-solid); --pdm-glass-filter: none; }
}
@media (prefers-contrast: more) {
  :host { --pdm-glass-border: 1px solid rgba(255, 255, 255, 0.45); --pdm-label-2: rgba(255, 255, 255, 0.84); }
}
@media (forced-colors: active) {
  .surface { background: Canvas !important; color: CanvasText !important; border: 1px solid CanvasText !important;
             backdrop-filter: none !important; box-shadow: none !important; }
  .row:focus-visible, .pill:focus-visible { outline: 2px solid Highlight !important; }
}
@media (prefers-reduced-motion: reduce) {
  :host { --pdm-spring: linear(0, 1); --pdm-dur-pop: 120ms; --pdm-dur-recede: 120ms; }
}
```

### 2.3 Pill Anatomy

```text
 Idle (single tier)       Idle (multi-tier)         Hover                       Ghost        Sent
 ╭───────────────╮        ╭──────────────╮         ╭───────────────────╮        ╭───╮        ╭─────────╮
 │ ⤓  Download   │        │ ⤓  4K · 3    │         │ ⤓  4K · 3  │  ×  │        │ ⤓ │        │ ✓  Sent │
 ╰───────────────╯        ╰──────────────╯         ╰───────────────────╯        ╰───╯        ╰─────────╯
  30px tall, r=15         best tier · tier count    × revealed on hover         30×30 α.25    green ✓
```

- **Container:** `height: 30px; border-radius: 15px; padding: 0 11px 0 8px; gap: 6px; min-width: 30px; max-width: 168px;` using `--pdm-glass-bg`, `--pdm-glass-filter`, `--pdm-glass-border`, and `--pdm-shadow-pill`.
- **Hit Area:** Strictly equals `.pill`'s painted box (`.wrapper { pointer-events: none; } .pill { pointer-events: auto; }`).
- **PDM Glyph:** `16 × 16` SVG, `1.75px` stroke, `--pdm-label`. Shows a `6px` muted status dot at bottom-right only in `OFFLINE` state.
- **Label:** Single tier → `Download`; multiple tiers → `4K · 3` (`font-variant-numeric: tabular-nums`); live → static `6px` `--pdm-danger` dot + `Live` (never pulsing).
- **Dismiss (`×`):** Revealed on pill hover/focus via `1px × 16px` `--pdm-separator` divider + `18 × 18` circle button (`24 × 24` invisible `::before` hit pad inside the pill's horizontal extension).
- **Interactions:** Hover → `--pdm-glass-bg-strong` (`120 ms`); Pressed → `scale(0.97)` (`80 ms`); Focus → `2px solid var(--pdm-accent); outline-offset: 2px` (`:focus-visible` only).

### 2.4 Placement, Collision Avoidance & Per-Domain Drag

Coordinates are relative to the `<video>` content box (`12 px` inset). **The bottom 25% of the video rect is strictly forbidden** (protects controls, scrubbers, and `::cue` subtitles).

| Slot | Offset | Typical Use |
|---|---|---|
| `TR` (default) | `top: 12px; right: 12px` | Standard players (YouTube watch, Bilibili, X, Reddit) |
| `TL` | `top: 12px; left: 12px` | Right-stacked vertical chrome (Vimeo) |
| `TR-low` | `top: 56px; right: 12px` | Players with `44 px` top title bars (YouTube embeds) |
| `TL-low` | `top: 56px; left: 12px` | Top-left info strips (Twitch) |
| `R-mid` / `L-mid` | `top: 38%; right/left: 12px` | Crowded corners fallback |

**Collision Test:**
1. Preference order: user-dragged slot for `etld1` → site-profile preferred slot → `TR, TL, TR-low, TL-low, R-mid, L-mid`.
2. Sample 5 points (4 corners + center of `pillRect + 6px`) via `document.elementsFromPoint()`. Collides if any non-PDM visible (`opacity ≥ 0.1`) interactive element (`button, a[href], input, [role="button"], [tabindex]:not([tabindex="-1"])`) sits underneath.
3. If all 6 slots collide, pick `TR-low` and set `data-crowded` (ghosts faster: `1.5 s`).
4. Re-evaluate only on first show, `ResizeObserver`, and pointer-enter of video rect (debounced `120 ms`, max 1 slot move per `2 s`, animated `280 ms --pdm-spring`). Never during scroll.

**Per-Domain Drag:** `pointerdown` on pill body (not `×`) + move `> 4 px` enters drag (`scale(1.04)`, `--pdm-shadow-pill-drag`, constrained to top 75% of video). Release snaps to nearest allowed slot (`320 ms --pdm-spring`) and persists `{ etld1, slot }` in `chrome.storage.local['pill.pos']`. `Esc` cancels drag.

### 2.5 Pill State Machine & Auto-Fade Timing

| State | Visual | Entry | Exit |
|---|---|---|---|
| `HIDDEN` | `opacity: 0; pointer-events: none` | Ineligible, ad active, PiP, fullscreen idle, Strategy B scroll | → `IDLE` on eligibility + (hover OR first detection unless muted-autoplay) |
| `IDLE` | `opacity: 0.92` | Pointer enters video rect or initial detection | → `GHOST` after `2.5 s` inactivity (`1.5 s` if crowded), pointer leave, or `3.0 s` post-detection |
| `GHOST` | `30 × 30` glyph-only circle, `opacity: 0.25` (label fades `120 ms`, width collapses `220 ms`, total `400 ms`) | Inactivity | → `IDLE` on pointer enter (`160 ms`) |
| `HOVER` | `--pdm-glass-bg-strong`, `×` revealed | Pointer over pill | → `IDLE` on leave |
| `OPEN` | Pill stays in `HOVER`; popover open | Click / `Enter` / `Alt+Shift+D` | → `IDLE` on `Esc`, outside `pointerdown`, detach, or scroll `> 48 px` |
| `SENDING` | `14 px` spinner (shown only if ack latency `> 150 ms`) | Direct shortcut send | → `SENT` / `ERROR` |
| `SENT` | Morphs to `--pdm-success` `✓` (`240 ms` stroke draw) + `Sent` | `media.download` ok | → `IDLE` after `2.0 s` |
| `ERROR` | `--pdm-warning` `!` + `Retry` | Daemon error / timeout | → `IDLE` after `4.0 s` or click retry |
| `PROTECTED` | Lock glyph + `Protected`, hover-only (never ghosts) | All detected tiers are DRM | → `HIDDEN` on leave |
| `OFFLINE` | Normal label + muted status dot on glyph | Daemon unreachable | Click opens popover with `Start PDM` banner |
| `FS_IDLE` / `FS_HIDDEN` | Fullscreen mode: `2.5 s` pointer inactivity → `HIDDEN` (matches native controls) | `fullscreenchange` | Any `pointermove` → `FS_IDLE` |

### 2.6 Dismiss & Snooze Mini-Menu

Clicking `×` opens a `220 px` glassmorphic mini-menu anchored below `×` (`32 px` rows):
1. **Hide for this video** → stored in `chrome.storage.session` (`dismissed.<media_key>`); stream stays in toolbar popup.
2. **Hide on `example.com`** → `siteOverrides[etld1].pill = 'off'` (`chrome.storage.sync`).
3. **Never show floating button** → `settings.pillMode = 'toolbar-only'` (`chrome.storage.sync`).

Every choice displays a `5 s` reversible toast (`Hidden on example.com · Undo`).

### 2.7 Event & Listener Hygiene
- All UI listeners attach inside the closed shadow root and gate on `e.isTrusted === true`.
- The Alt-bypass modifier tracker ignores any event whose `composedPath()` includes `pdm-sniffer` or `pdm-toast`.

### 2.8 Expanded Stream Picker Popover

#### 2.8.1 Layout & Geometry

```text
╭────────────────────────────────────────────╮  width: 300px (260px if video < 360px; max 320px)
│  Big Buck Bunny — 4K Remaster          ⋯   │  Header 52px: sanitized title + meta
│  youtube.com · 10:34 · Audio: English ▾    │  (Audio picker shown only if >1 audio track)
├────────────────────────────────────────────┤  1px --pdm-separator (inset 10px)
│  Video                                     │  Section label 24px (sentence case)
│ ┌──────┐ 60fps · MP4 · Auto-Mux         ⤓  │  Row 48px (two-line)
│ │  4K  │ DASH · H.264 + AAC · ≈ 2.14 GB    │  First downloadable badge uses --pdm-accent-fill
│ └──────┘                                   │
│  1080p   MP4 · Lossless Copy            ⤓  │
│          HLS · H.264 + AAC · ≈ 812 MB      │
│  720p    WebM                           ⤓  │
│          Direct · VP9 + Opus · 402 MB      │  Authoritative Content-Length → no "≈"
│  Audio                                     │
│  ♪       M4A · 256 kbps                 ⤓  │
│          AAC · ≈ 19.6 MB                   │
│  ▸ All formats (9)                         │  Disclosure row 32px (in-place expand)
├────────────────────────────────────────────┤
│  Alt+Click to configure        Open PDM ↗  │  Footer 36px
╰────────────────────────────────────────────╯
```

- **Surface:** `--pdm-glass-bg-strong`, `--pdm-glass-filter`, `--pdm-glass-border`, `border-radius: 14px`, `--pdm-shadow-popover`, `padding: 6px`, `max-height: min(440px, available - 16px)`, `overscroll-behavior: contain`.
- **Opening Motion:** `opacity: 0; translateY(-4px) scale(0.96)` → `1` over `280 ms --pdm-spring` (`transform-origin` anchored to the pill's corner; **no per-row stagger**). Close: `140 ms --pdm-ease-in`.
- **Flip-Aware Positioning:** Prefers CSS Anchor `position-try-fallbacks: flip-block, flip-inline, flip-block flip-inline;` (fallback JS flips above if space below `< min(height, 240px)` and clamps within `8 px` of viewport).
- **Audio Track Selector:** Appears in header line 2 only when `> 1` audio language/role exists; sets `selection.audio_id` across all video rows.

#### 2.8.2 Labeling Grammar & Size Formatting
- **Resolution Badge** (keyed on **short side** so vertical `1080 × 1920` shows `1080p`): `≥4320 → 8K`, `≥2160 → 4K`, `≥1440 → 2K`, `≥1080 → 1080p`, `≥720 → 720p`, `≥480 → 480p`, `≥360 → 360p`, unknown → `Video`, audio-only → waveform SVG (`Audio`). First recommended row badge fills `--pdm-accent-fill` with `#FFFFFF` text; subsequent badges use `--pdm-fill-badge`.
- **Mux Clarity Notes:**
  - `Auto-Mux`: separate video + audio tracks combined losslessly (`ffmpeg -c copy` / native fMP4 remux).
  - `Lossless Copy`: single muxed HLS TS stream re-containerized to MP4/MKV without re-encoding.
  - Omitted for progressive direct downloads.
  - Tooltip: *"Video and audio are combined without re-encoding. No quality loss."*
- **Codec Normalization:** `avc1.* → H.264`, `hvc1/hev1 → HEVC`, `av01 → AV1`, `vp09/vp9 → VP9`, `mp4a.40.* → AAC`, `ac-3 → AC-3`, `ec-3 → E-AC-3`, `opus → Opus`.
- **Size Formatting** (shared with `design-system.md` §3.3 — SI 3 sig digits, IEC opt-in): exact `1.24 GB`, bitrate estimate `≈ 1.2 GB`, live `Live · 8 Mbps`, duration-only `10:34`, unknown `Size unknown`.

#### 2.8.3 Best-First Sorting Order
1. Downloadable before Protected (DRM always forms a bottom `Protected` section).
2. Video before Audio-only.
3. Short-side resolution descending.
4. Frame-rate bucket (`≥50 fps` first).
5. SDR before HDR by default (`settings.preferHdr` flips this).
6. Codec preference: default *Compatibility* (`H.264 > HEVC > VP9 > AV1`); optional *Efficiency* (`AV1 > HEVC > VP9 > H.264`).
7. Bitrate descending → protocol tiebreak (`Direct > HLS > DASH`).

#### 2.8.4 Protected (DRM) Presentation
- Individual DRM rows render at `--pdm-label-3` with a `14 px` lock glyph, `Protected (DRM)`, and scheme label (`Widevine` / `PlayReady` / `FairPlay`), `aria-disabled="true"` (focusable for screen readers, non-actionable).
- If **all** streams on the video are DRM, replace the popover body with a single calm block:
  > 🔒 **This video is protected**  
  > It uses DRM (`Widevine`), so PDM can't save it.

#### 2.8.5 One-Click Send & Configure Flow
- **Primary Click / `Enter`:** Sends `media.download` (`protocol-and-ipc.md` §5.2) with `source`, `selection`, `manifest_body` (≤ 384 KiB, or `null` if larger), and sanitized `page_title`.
  - If ack takes `> 150 ms`, trailing slot renders a `14 px` spinner (timeout `10 s` per `protocol-and-ipc.md`).
  - On `{ task_id }` ack: trailing slot draws a `--pdm-success` `✓` (`240 ms`), primary line cross-fades (`180 ms`) to `Sent to PDM`, polite `aria-live` announces *"Sent to PDM"*, popover holds `900 ms` and closes, pill flashes `SENT` (`2.0 s`). Row keeps a subtle `✓` badge for the page lifetime.
  - **Toast Policy:** Off by default for pill/popup clicks (in-place checkmark already confirms); On for context-menu, keyboard-shortcut, and intercepted downloads.
- **Configure in PDM:** `Alt+Click`, `Alt+Enter`, or row `⋯` → `Configure in PDM…` calls **`download.create`** (`{ items: [{ source, filename, page_title, page_origin }], mode: "configure" }`) for progressive/direct streams (or dispatches `media.download` + `ui.open { view: "tasks", task_id }` to inspect/adjust in PDM), avoiding any `pdm://` protocol prompt or CLI URL exposure.
- **Copy Stream URL:** Copies manifest/media URL and shows footnote toast `Copied · link may expire`.

#### 2.8.6 Error & Offline States (Mapped Strictly from `protocol-and-ipc.md` Error Codes)

| Wire Error Code | Popover Copy | Action |
|---|---|---|
| `DAEMON_UNREACHABLE` / pipe unavailable | Top banner: `PDM isn't running` | `Start PDM` (`pdm://launch` / native-host auto-spawn per `protocol-and-ipc.md` §2.4) |
| `HOST_NOT_FOUND` / `HOST_FORBIDDEN` | Top banner: `PDM isn't connected to this browser` | `Fix…` → opens onboarding diagnostic page (§6.3) |
| `MANIFEST_CHANGED` / `AUTH_EXPIRED` / `HTTP_FORBIDDEN` | Row: `Link expired — reload the page` | `Reload` |
| `UNSUPPORTED_ENCRYPTION` | Row: `Protected (DRM)` | None |
| `UNSUPPORTED_LIVE` | Row: `Live streams coming in a future update` | None (until Phase 3 live HLS/DASH lands) |
| `MUXER_UNAVAILABLE` | Row: `FFmpeg required to combine video & audio` | `Setup in PDM` → `ui.open { view: "settings" }` |
| `DISK_FULL` | Row: `Not enough disk space` | `Open PDM` → `ui.open { view: "tasks" }` |
| `TIMEOUT` / `STORAGE_BUSY` / `UPSTREAM_ERROR` | Row: `Couldn't send to PDM` | `Retry` |

#### 2.8.7 Floating Toast (`pdm-toast` Top-Layer Host)
- `36 px` tall, `border-radius: 18px`, `max-width: 380px`, fixed `bottom: 20px; right: 20px`, `role="status"`.
- Uses dark or light glass matching `prefers-color-scheme` (off-video surface).
- Content: `16 px` glyph + `Downloading in PDM · filename` (middle-ellipsis, max `160 px`) + `Open` (`--pdm-accent`) + for intercepted downloads only, `Use Chrome` (`--pdm-label-2`).
- Coalesces rapid bursts (`3 downloads sent to PDM · Open`), auto-dismisses after `4000 ms` (paused on hover/focus), suppressed during fullscreen video playback.

### 2.9 Multi-Video Pages (Feeds: X, Reddit, News)
- **Hard invariant: at most one pill per frame.**
- Active video selection: (1) eligible `<video>` under pointer → (2) playing (`!paused`) eligible `<video>` with intersection ratio `≥ 0.5` and largest visible area → (3) none.
- Switching videos cross-fades cleanly (`120 ms` out / `180 ms` in) — never animates a pill flying across the feed.

### 2.10 Accessibility Contract
- Pill: `<button aria-haspopup="menu" aria-expanded="...">`, accessible name *"Download video with PDM, best quality 4K, 3 qualities available"*.
- Popover: `role="menu"`, rows `role="menuitem"`, grouped with `role="group"` + `aria-labelledby`. Protected rows carry `aria-disabled="true"`.
- Keyboard opening focuses the first downloadable row; focus is trapped while open; `Esc` returns focus to the pill (second `Esc` restores focus to the page).
- Automated contrast audit verifies `≥ 4.5:1` against `--pdm-glass-bg-strong` composited over pure `#FFFFFF` video frames.

---

## 3. Extension Toolbar Popup (`360 × ≤480 px`)

Rendered as an extension HTML document using solid layered Apple HIG grouped surfaces synced with `prefers-color-scheme` and `design-system.md`:

| Token | Light | Dark |
|---|---|---|
| Window Background (`--pdm-popup-bg`) | `#F3F3F3` | `#1C1C1E` |
| Grouped Card (`--pdm-popup-card`) | `#FFFFFF` | `#262629` |
| Primary / Secondary / Tertiary Label | `#1D1D1F` / `#55555C` / `#6E6E76` | `#F5F5F7` / `#AEAEB5` / `#8A8A92` |
| Hairline Separator | `rgb(0 0 0 / 0.08)` | `rgb(255 255 255 / 0.08)` |
| Accent Fill / Text | `#0071E3` / `#0066CC` | `#0A74DA` / `#409CFF` |
| Success / Warning | `#1E9E4A` / `#C77700` | `#30D158` / `#FF9F0A` |

### 3.1 Layout & First-Frame Discipline

```text
┌──────────────────────────────────────────────┐ 360px
│ [◆] PDM   (● Connected · v0.1.0)       [⏻▾] │ Header 52px (opt-in v1.1: · 12.4 MB/s)
├──────────────────────────────────────────────┤
│ ⏸ Interception paused · 14:32 left   Resume │ Conditional banner 32px
├──────────────────────────────────────────────┤
│ On this page · 3           [ All | Audio ]   │ Section header 28px
│ ┌──────────────────────────────────────────┐ │
│ │ ▣ Big Buck Bunny — 4K Remaster          │ │ Group header 40px
│ │   youtube.com · 10:34                    │ │
│ │  [4K] 60fps · MP4 · Auto-Mux   ⤓  🔗  ⋯ │ │ Row 40px (max 3 shown → "Show n more")
│ │  [1080p] MP4 · Lossless Copy   ⤓  🔗  ⋯ │ │
│ └──────────────────────────────────────────┘ │
├──────────────────────────────────────────────┤
│ Sent from browser · 2                      ⌄ │ 32px collapsible (session-scoped)
│  Big Buck Bunny — 4K.mp4         Sent · Open │ Row 40px
│  ubuntu-24.04.iso                Sent · Open │
├──────────────────────────────────────────────┤
│ Floating button on youtube.com        (●○)  │ 36px
│ Send downloads from youtube.com to PDM (●○) │ 36px
│ ⚙ Settings                       Open PDM ↗ │ Footer 32px
└──────────────────────────────────────────────┘ max 480px
```

- **Zero Resize Jank:** The popup renders synchronously from `chrome.storage.session['popup.snapshot.<tabId>']` on frame 0 before hydrating the live Service Worker port—never flashes a spinner on open.
- **Header Status Pill (`22 px` tall, `tabular-nums`):**
  - Connected: `--pdm-success` dot + `Connected` (with `· v0.1.0`; if v1.1 `native.summary` capability is enabled, shows `Connected · 12.4 MB/s` at 1 Hz).
  - Interception Paused: `--pdm-warning` dot + `Paused` (click opens resume menu).
  - Daemon Offline: muted dot + `PDM isn't running` + inline `Start PDM` accent button.
  - Host Missing: muted dot + `Not connected` + `Fix…` button → onboarding diagnostic card (§6.3).
- **Interception Switch + Timed Pause Menu (`▾`):** `Pause for 15 minutes`, `Pause for 1 hour`, `Pause on this site`, `Pause everywhere`, `Resume`. Timed pauses schedule `chrome.alarms` and update browser-local pause state immediately (layered atop daemon-synced `rules.interception.paused` / `paused_sites`).
- **"On This Page" Media List:** Shows every non-ad `MediaItem` on the active tab across all frames/iframes/closed shadow roots. Segmented `[ All | Audio ]` filter exposes a clean audio-only view (including a synthetic `Audio only · best` row for split-track videos). Empty states cleanly distinguish *No media found*, *Restricted browser page (`chrome://`)*, and *Only DRM-protected media*.
- **"Sent from Browser" Mini-Feed (Least-Privilege Aligned — D10):**
  - Respects `protocol-and-ipc.md` §2.3's strict security boundary: `/api/v1/native` does **not** expose arbitrary desktop tasks or global files to the browser extension.
  - In v1 (Phase 2), this collapsible section lists up to 3 recent downloads dispatched by this browser profile (`{ task_id, filename, sent_at_ms }`, stored in `chrome.storage.session`), with one-click `Open PDM ↗` invoking **`ui.open { view: "tasks", task_id }`** over Native Messaging (zero external-protocol prompt; `pdm://launch` is reserved strictly for offline/broken-host recovery).
  - **Optional v1.1 Extension:** If a future `native.summary` capability is enabled in PDM Settings, `pdm-daemon` pushes sanitized `{ active, down_Bps }` and progress strictly for `task_id`s originated by that `profile_id`.
- **Per-Site Quick Controls (Positive Phrasing):**
  - `Floating button on {etld1}` (`siteOverrides[etld1].pill`, immediately fades active pill within `140 ms` when toggled off).
  - `Send downloads from {etld1} to PDM` (`siteOverrides[etld1].intercept`; off = bypass PDM on this site).
  - `etld1` computed via bundled Public Suffix List snapshot.
- **Toolbar Action Icon States:**
  - Normal: monochrome PDM glyph; Media detected: accent badge (`#0A84FF`, white `tabular-nums` count); Only DRM: no badge; Paused/Offline: 50% opacity glyph; Just captured: green `✓` badge (`#30D158`) for `1.5 s`.

---

## 4. Smart Download Interception & "Hold Alt to Bypass"

### 4.1 Crash-Safe Two-Phase Interception Pipeline (Aligned with `protocol-and-ipc.md` §5.3)

```text
content script (modifier) ─► SW gesture ring (TTL 1500 ms)
webRequest (passive)      ─► SW request ring (200/tab, TTL 60 s; mirrored minimal fields in storage.session)

downloads.onCreated ──► match request + <1 ms local rule eval (incl. Alt bypass)
                         ├─ Skip / Alt bypass ──► do nothing (ZERO flicker)
                         └─ Capture candidate ──► downloads.pause(browser_download_id)
                                                  downloads.onDeterminingFilename returns true (async)
                                                  persist capture_id in chrome.storage.local (no secrets!)
                                                  Phase 1: send `intercept.download` (timeout 1.5 s)
                                                   ├─ { accepted: true, state: "prepared" }
                                                   │    → downloads.cancel(id) + downloads.erase({ id })
                                                   │    → Phase 2: send `intercept.commit` ({ capture_id })
                                                   │    → clear local journal + show capture toast
                                                   └─ { accepted: false } OR 1.5 s timeout / offline
                                                        → send `intercept.abort` ({ capture_id })
                                                        → call saved suggest() + downloads.resume(id)
                                                        → show calm fallback toast (if daemon timed out)
```

- **Zero Lost Downloads on Crash:** Because `pdm-daemon` durably writes the encrypted request into SQLite `handoffs (state='prepared')` *before* the extension cancels Chrome's download, any Service Worker restart or native host crash between `cancel()` and `commit()` is reconciled automatically on wake via `intercept.status` → idempotent `intercept.commit`.
- **Zero Save-As Dialogs:** Holding `downloads.onDeterminingFilename` (`return true`) prevents Chrome's Save-As prompt from flashing while the 1.5 s Phase-1 handshake completes (typically `< 15 ms` over Named Pipe).

### 4.2 `<1 ms` Local Interception Decision Matrix

Evaluated synchronously in Service Worker memory against daemon-synced `rules.interception` (`protocol-and-ipc.md` §5.2) + browser-local site overrides (first match wins):

| # | Condition | Action |
|---|---|---|
| 1 | `item.byExtensionId` set (PDM or another extension) | Skip |
| 2 | Global pause, timed pause, `rules.interception.paused`, `paused_sites`, or `siteOverrides[etld1].intercept === false` | Skip |
| 3 | Correlated **`Alt`** gesture (bypass) | **Skip with zero flicker** |
| 4 | Correlated **`Shift+Alt`** gesture (force capture) | Capture (overrides size/extension gates 7–11) |
| 5 | URL scheme ∉ `{http:, https:}` (`blob:`, `data:`, `file:`, `chrome:`) | Skip |
| 6 | Native host disconnected / user explicitly quit daemon | Skip (Chrome handles natively; single unobtrusive popup notice per session) |
| 7 | Matches modern exclusion list or daemon `rules[]` with `action: "skip"` | Skip |
| 8 | `Sec-Fetch-Dest: empty` (XHR/fetch) with no trusted user gesture within `1500 ms` and not a streaming manifest | Skip (protects web-app blob/token fetch flows) |
| 9 | Size known and `< rules.interception.min_bytes` (default `1 MB`, tunable `0–50 MB`), OR `audio/* < 256 KB` without `Content-Disposition: attachment` | Skip |
| 10 | Size unknown and `rules.interception.unknown_size === "skip"` and extension ∉ capture allowlist | Skip |
| 11 | `POST` without replayable captured body (`> 256 KiB` decoded or multipart file upload) | Skip |
| 12 | Incognito tab and "Capture in private windows" disabled | Skip |
| 13 | Matches `rules[]` `action: "intercept"` or `default_action === "intercept"` | **Capture (Two-Phase Handoff)** |

**Default Capture Extensions:** Archives (`zip 7z rar tar gz bz2 xz zst iso img dmg`), Installers (`exe msi msix msixbundle appx`), Media (`mp4 mkv webm mov avi m4v mp3 m4a flac wav opus aac`), Disk/VM (`vhd vhdx qcow2 ova`), Documents (`pdf epub` only with `Content-Disposition: attachment`).

**Modern Built-In Exclusion List** (replaces IDM's 2008 `defexclist.txt`):
- Browser & OS component updaters (`update.googleapis.com`, `edgedl.me.gvt1.com/edgedl/release2/*`, `*.windowsupdate.com`, `msedge.b.tlu.dl.delivery.mp.microsoft.com`).
- Widevine CDM binaries (`*/widevine-cdm/*`, `dl.google.com/widevine-cdm/*`).
- Session/token-bound in-browser PDF/document previews (`*.overleaf.com/project/*/output/*`, XHR-initiated SharePoint/Docs exports).
- Localhost/RFC 1918 targets (`localhost`, `127.0.0.1`, `[::1]`, `*.local`) unless explicitly allowlisted by user LAN rules (matching `protocol-and-ipc.md` §5.3 SSRF boundary).

### 4.3 "Hold Alt to Bypass" & `Shift+Alt` Force-Capture Mechanics

```ts
// Content script (isolated world, all frames, document_start)
let mods = { alt: false, shift: false, ctrl: false, t: 0 };
const reset = () => { mods = { alt: false, shift: false, ctrl: false, t: 0 }; };

addEventListener('keydown', e => { if (e.isTrusted) mods = { alt: e.altKey, shift: e.shiftKey, ctrl: e.ctrlKey, t: performance.now() }; }, true);
addEventListener('keyup',   e => { if (e.isTrusted) mods = { alt: e.altKey, shift: e.shiftKey, ctrl: e.ctrlKey, t: performance.now() }; }, true);
addEventListener('blur', reset, true);
addEventListener('visibilitychange', () => { if (document.hidden) reset(); }, true);

addEventListener('pointerdown', e => {
  if (!e.isTrusted || e.button > 1 || isFromPdmUi(e)) return;
  const anchor = findAnchorInPath(e.composedPath()); // supports open shadow roots
  if (anchor && (e.altKey || e.shiftKey)) {
    chrome.runtime.sendMessage({
      type: 'gesture',
      t: Date.now(), alt: e.altKey, shift: e.shiftKey, ctrl: e.ctrlKey,
      href: anchor.href, kind: 'pointer', frameUrl: location.href
    });
  }
}, true);
```
- **Zero Overhead on Normal Clicks:** Messages are sent only when `Alt` or `Shift` is actively held.
- **Why Alt-Bypass Is Zero-Flicker:** Sending on `pointerdown` reaches the Service Worker tens of milliseconds before Chrome fires `downloads.onCreated`; PDM simply skips interception and lets Chrome's native `Alt+Click` download flow run untouched (never calling `preventDefault()`).
- **SW Correlation (`1500 ms` TTL, D4):** (1) `item.url === gesture.href` → (2) `item.finalUrl` / `item.url` in `webRequest` redirect chain originating from `gesture.href` → (3) sole pending gesture whose `frameUrl` matches `item.referrer`. Consumed on match.
- **`Shift+Alt` Force-Capture:** On trusted `click` with `altKey && shiftKey` on an `http(s)` anchor, calls `preventDefault()` + `stopImmediatePropagation()` and invokes **`download.create`** (`{ items: [{ source, filename, page_title, page_origin }], mode: "start" }`) + capture toast (configurable toggle in extension settings, default on).

### 4.4 Context Menus & Batch Link Picker
- `Download link with PDM` (`contexts: ['link']`) → invokes **`download.create`** (`items: [1]`, `mode: "start"`) with link URL + referrer + captured cookies + `page_title`.
- `Download video/audio with PDM` (`contexts: ['video', 'audio']`) → opens floating popover on the right-clicked `<video>` if bound to a manifest/`blob:`, or invokes **`download.create`** (`items: [1]`, `mode: "start"`) for progressive `srcUrl`.
- `Download all links with PDM…` (`contexts: ['page', 'selection']`) → opens a `760 × 600` Apple-styled Batch Picker popup window with category filter chips (`All · Video · Audio · Archives · Documents · Images · Software · Other`), search box, virtualized table (`36 px` rows), pre-checked downloadable extensions, and keyboard selection (`Space`, `Ctrl+A`, `Shift+↑/↓`, `Enter`). Submits up to 100 selected links per call via **`download.create`** (chunking larger batches cleanly) with shared page referrer, `page_title`, `page_origin`, and captured cookies.

---

## 5. Keyboard Shortcuts & Power-User Flows

### 5.1 `manifest.json` Commands
```json
"commands": {
  "_execute_action":          { "suggested_key": { "default": "Alt+Shift+M" }, "description": "Open PDM popup" },
  "open-media-picker":        { "suggested_key": { "default": "Alt+Shift+D" }, "description": "Show download options for active video" },
  "toggle-site-interception": { "suggested_key": { "default": "Alt+Shift+P" }, "description": "Pause or resume PDM on this site" },
  "send-best-quality":        { "description": "Send current video's best quality to PDM (unbound by default)" }
}
```
- `open-media-picker`: focuses and opens the floating popover on the active video (or opens the toolbar popup if none is eligible).
- `toggle-site-interception`: toggles `siteOverrides[etld1].intercept` and shows a `4 s` Undo toast.
- `send-best-quality`: immediately dispatches sort-rank #1 non-DRM tier (`SENT` pill state or toast + `✓` badge).

### 5.2 In-Page Popover Keyboard Navigation (Focus-Scoped Only)

| Context | Key | Action |
|---|---|---|
| Pill focused | `Enter` / `Space` / `↓` | Open popover, focus first downloadable row |
| Pill focused | `Delete` / `Backspace` | Open dismiss mini-menu |
| Popover | `↑` / `↓` / `Home` / `End` | Navigate rows (wraps; announces DRM rows as disabled) |
| Popover | `Enter` / `Alt+Enter` | Instant download / Configure in PDM |
| Popover | `→` / `←` | Open / close row submenu (`Download now`, `Configure in PDM…`, `Copy stream URL`) |
| Popover | `Ctrl+C` | Copy focused row's stream URL |
| Popover | `A` | Toggle `All formats (n)` disclosure |
| Popover | `4`, `1`, `7`, `a` | Type-ahead jump to `4K`, `1080p`, `720p`, `Audio` |
| Popover | `Esc` | Close popover & focus pill (second `Esc` restores page focus) |

---

## 6. Zero-Friction Onboarding & Native Host Health UX

### 6.1 First-Install Flow (`welcome.html`)
Opened once on `chrome.runtime.onInstalled` (`reason === 'install'`):
- Centered `560 px` Apple card (`border-radius: 16px`, `32 px` padding) with `48 px` PDM mark + `Welcome to PDM`.
- Runs immediate `hello` handshake over `chrome.runtime.connectNative('com.pdm.native_host')` (`1500 ms` timeout; no spinner for the first `400 ms` so fast local handshakes feel instantaneous).

### 6.2 Connected State (One-Step Ready)
- Animated `--pdm-success` checkmark (`300 ms` stroke draw): **`PDM is connected and ready`** (`PDM 0.1.0 · Chrome 131 · Protocol v1`).
- Two instant-save preferences (no Save button):
  1. `Floating download button`: segmented `[ Smart | Toolbar only ]` (default `Smart`).
  2. `Send browser downloads to PDM`: toggle (default `On`).
- Compact tip footer: *"Hold `Alt` while clicking to use Chrome instead. `Shift+Alt+Click` sends any link to PDM."* + links to `Customize shortcuts` (`chrome://extensions/shortcuts`, D6) and `Allow in private windows` (`chrome://extensions/?id=<id>`).

### 6.3 Diagnostic Recovery Card (Not Connected)
Replaces the connected card with a serene 3-step checklist — **never exposes raw `chrome.runtime.lastError` strings in primary copy**:
1. `PDM app installed`
2. `Browser connection registered` (`com.pdm.native_host`)
3. `PDM is running`

| Raw Condition | Mapped State | Primary Action |
|---|---|---|
| `Specified native messaging host not found.` | Registration `✗` | `Repair` → `pdm://repair-browser-integration?browser=chrome` (pre-explains Chrome's external protocol prompt; fallback `Install PDM`) |
| `Access to the specified native messaging host is forbidden.` | Registration `✗` ("Browser profile not authorized") | `Repair` (updates `allowed_origins` in `com.pdm.native_host.json`) |
| `Native host has exited.` | Registration `⚠` | `Repair` → `Try again` |
| `hello.result` `{ running: false }` / `DAEMON_UNREACHABLE` | Connected `✓`, Running `✗` | `Start PDM` (`pdm://launch` or native-host spawn) |
| Timeout `> 1500 ms` | Running `⚠` | `Try again` |

- **Auto-Recovery:** Re-probes every `3 s` for `60 s` while open; morphs seamlessly into Connected (`300 ms` crossfade) once `pdm-daemon` comes online.
- **Copy Diagnostics:** Copies sanitized JSON (`extension_version`, `browser`, `os`, mapped code, checked registry key path — **zero URLs, cookies, or history**).

### 6.4 Steady-State Connection Health
- Keeps one `connectNative('com.pdm.native_host')` port open while connected (which keeps the MV3 Service Worker warm on Chrome ≥ 105).
- Exponential reconnect backoff on disconnect: `1s → 2s → 5s → 15s → 30s` cap. Respects explicit user quit (`protocol-and-ipc.md` §2.4) by using passive `ping` (never respawning an explicitly quit daemon).

---

## 7. Extension ↔ Native Host ↔ Daemon Wire Contract (Aligned with `protocol-and-ipc.md` v1)

### 7.1 Transport & Framing
```text
extensions/pdm-browser (MV3 SW)
  ──[ Chrome Native Messaging: 4-byte LE u32 length + UTF-8 JSON (ext→host <= 1 MiB, host→ext <= 512 KiB) ]──►
crates/pdm-native-host (com.pdm.native_host, <500 KiB sync binary)
  ──[ WebSocket (pdm.native.v1) over \\.\pipe\PDM\v1\<sid_hash>\<instance_nonce> ]──►
crates/pdm-daemon (/api/v1/native)
```
- **Host Manifest:** `%LOCALAPPDATA%\PDM\NativeMessaging\com.pdm.native_host.json` (`name: "com.pdm.native_host"`, `type: "stdio"`, exact allowlisted Chrome/Edge extension origins).
- **Frame Caps (Asymmetric, Validated Pre-Allocation — D9):**
  - `ext → host`: **`1 MiB` (`1,048,576` bytes)** max serialized JSON frame.
  - `host → ext`: **`512 KiB` (`524,288` bytes)** max serialized JSON frame.
  - `manifest_body`: **`384 KiB` (`393,216` chars UTF-8)** cap. If raw manifest exceeds `384 KiB` or the serialized request frame exceeds `1 MiB`, extension sets `manifest_body: null` so `pdm-daemon` fetches directly with captured auth context.

### 7.2 Canonical v1 Native Messaging Envelopes (`protocol-and-ipc.md` §5.2 & §6)

```ts
// Request (Ext -> Host -> Daemon)
interface NativeRequest<TType extends string, TPayload> {
  id: string;        // UUIDv4 (also serves as idempotency key for media.download)
  type: TType;
  version: 1;
  payload: TPayload;
}

// Response (Daemon -> Host -> Ext)
interface NativeResponse<TType extends string, TPayload> {
  id: string;
  type: `${TType}.result` | 'error';
  version: 1;
  payload: TPayload; // or Error { code, message, retryable, details }
}

// Unsolicited Push (Daemon -> Host -> Ext; id MUST be null)
interface NativeEvent {
  id: null;
  type: 'rules.sync';
  version: 1;
  payload: { rev: number; interception: InterceptionRules };
}
```

| `type` | Request Payload (`protocol-and-ipc.md` §6) | Response Payload | Timeout | UX Trigger |
|---|---|---|---:|---|
| `hello` | `Hello { profile_id, browser, extension_version }` | `Welcome { running, daemon_version, boot_id, rules }` | 3 s | SW startup & onboarding probe |
| `ping` | `{}` | `Welcome` | 1 s | Passive liveness check (never respawns quit daemon) |
| `intercept.download` | `Capture` | `Decision` (`{ accepted: true, task_id, state: "prepared" }` or `{ accepted: false, fallback_to_browser: true, reason }`) | 1.5 s | Phase 1 download interception (`downloads.onDeterminingFilename`) |
| `intercept.commit` | `{ capture_id }` | `HandoffState { state, task_id }` | 3 s | Phase 2 after `downloads.cancel()` succeeds |
| `intercept.abort` | `{ capture_id }` | `HandoffState` | 3 s | Abort prepared handoff if Chrome cancel failed / fallback |
| `intercept.status` | `{ capture_id }` | `HandoffState` | 3 s | Reconcile pending handoff after MV3 SW restart |
| `media.probe` | `BrowserProbe { source, manifest_body?, page_title?, hint? }` | `Info` (redacted `suggested_path` to filename; includes `media: Manifest` with `fingerprint`, `tracks[]` [incl. `label`, `hdr`], `variants[]`) | 12 s | Popover open → authoritative stream/track reconciliation |
| `media.download` | `BrowserMedia { source, selection, manifest_body?, page_title? }` | `{ task_id }` | 10 s | One-click send from floating pill, popup, or shortcut |
| `download.create` | `DownloadCreate { items: [1..100], mode?: "start" \| "configure" }` | `{ task_ids: string[] }` | 10 s | `Shift+Alt` force-capture, context-menu link / batch picker, `Configure in PDM…` (enforces SSRF & no-arbitrary-path rules) |
| `ui.open` | `UiOpen { view?: "tasks" \| "settings", task_id?: string \| null }` | `{ launched: boolean }` | 3 s | Connected `Open PDM ↗`, toast `Open`, `Setup in PDM` (no external-protocol prompt) |
| `rules.ack` | `{ rev }` | `{}` | 2 s | Confirms extension compiled latest `rules.sync` |

### 7.3 Exact Payload TypeScript Interfaces (`protocol-and-ipc.md` §6 Match)

```ts
interface HttpHeaders {
  cookie?: string;             // Serialized from chrome.cookies.getAll (incl. CHIPS partitionKey)
  authorization?: string;      // Present only if sent on original browser request
  'content-type'?: string;     // Required for POST download body replay fidelity (<= 256 chars)
  referer?: string;
  origin?: string;
  'user-agent'?: string;
  accept?: string;
  'accept-language'?: string;
}

interface HttpSource {
  type: 'http';
  url: string;
  method?: 'GET' | 'POST';
  headers?: HttpHeaders;
  post_body_base64?: string | null; // <= ~256 KiB decoded (<= 350,000 Base64 chars)
}

interface Capture {
  capture_id: string;          // UUIDv4 (idempotency & handoff journal key)
  browser_download_id: number;
  source: HttpSource;
  filename: string | null;
  size_bytes: number | null;
  mime: string | null;
  tab_id: number | null;
  page_origin: string | null;
  page_title?: string | null;  // Sanitized <= 512 chars
  rules_rev: number;
}

interface Selection {
  fingerprint: string;         // 64-hex SHA-256 from media.probe Info.media.fingerprint
  variant_id: string;
  primary_id: string;
  audio_id: string | null;
  container: 'original' | 'mp4' | 'mkv' | 'webm' | 'm4a';
}

interface BrowserProbe {
  source: HttpSource;
  manifest_body?: string | null; // UTF-8 <= 393,216 chars (384 KiB); null if worker-fetched or >384 KiB
  page_title?: string | null;    // Sanitized <= 512 chars
  hint?: Manifest;               // Optional client-side lite-parsed hint
}

interface BrowserMedia {
  source: HttpSource;
  selection: Selection;
  manifest_body?: string | null; // UTF-8 <= 393,216 chars (384 KiB)
  page_title?: string;           // Sanitized: NFC, stripped controls/BiDi, <= 512 chars
}

interface DownloadCreateItem {
  source: HttpSource;
  filename?: string | null;
  page_title?: string | null;    // Sanitized <= 512 chars
  page_origin?: string | null;
}

interface DownloadCreate {
  items: DownloadCreateItem[];   // 1..100 items
  mode?: 'start' | 'configure';  // default 'start'
}

interface UiOpen {
  view?: 'tasks' | 'settings';   // default 'tasks'
  task_id?: string | null;
}
```
*(Returned `Info.media.tracks[]` items include optional `label?: string | null` for HLS `#EXT-X-MEDIA NAME` display and `hdr?: boolean` for SDR-first / Prefer-HDR tier sorting per §2.8.3.)*

**Header & Cookie Security Rules:**
- Captured strictly from `onSendHeaders` (`extraHeaders`) + `chrome.cookies.getAll({ url, partitionKey })`.
- Drop hop-by-hop and conflicting headers (`Range`, `Host`, `Content-Length`, `Connection`, `Upgrade`, `Proxy-*`, `TE`, `Transfer-Encoding`).
- Cookies and `Authorization` travel exclusively over stdio → user-SID Named Pipe and are DPAPI-encrypted by `pdm-daemon`, scrubbed on task completion/cancel, and **never** written to `chrome.storage` or debug logs.

**Client-Side Lite Parser vs. Authoritative `media.probe`:**
- The extension ships a `≤ 6 KB` lite parser (HLS master `#EXT-X-STREAM-INF` / `#EXT-X-MEDIA` and DASH `AdaptationSet` / `Representation` / `ContentProtection`) purely to render the instant `4K · 3` pill badge and frame-0 popover rows.
- Opening the popover invokes `media.probe` (with `manifest_body` if captured); when `Info` returns with authoritative `fingerprint`, `tracks[]`, and `variants[]`, rows reconcile in place without reflow jumps.

---

## 8. Extension Storage Schema (`chrome.storage`)

| Key | Area | Type & Default |
|---|---|---|
| `settings.pillMode` | `sync` | `'smart' \| 'toolbar-only'` = `'smart'` |
| `settings.intercept.incognito` | `sync` | `boolean` = `false` |
| `settings.intercept.forceShiftAlt` | `sync` | `boolean` = `true` |
| `settings.toast` | `sync` | `{ pillSends: false, otherSends: true }` |
| `settings.codecPreference` | `sync` | `'compatibility' \| 'efficiency'` = `'compatibility'` |
| `settings.preferHdr` | `sync` | `boolean` = `false` |
| `siteOverrides` | `sync` | `Record<etld1, { pill?: 'on' \| 'off'; intercept?: boolean }>` (LRU-capped 400, sharded across sync keys) |
| `rules.cached` | `local` | `{ rev: number, interception: InterceptionRules }` (from `rules.sync` for `<1 ms` offline/wake eval) |
| `handoffs.pending` | `local` | `Record<capture_id, { browser_download_id, created_ms }>` (**zero URLs/cookies/headers**; crash reconciliation) |
| `pill.pos` | `local` | `Record<etld1, Slot>` (dragged corner preference) |
| `pause.local` | `session` | `{ until_ms: number \| null, scope: 'global' \| etld1 \| null }` (backed by `chrome.alarms`) |
| `popup.snapshot.<tabId>` | `session` | Serialized `MediaItem[]` + recent `task_id`s (`≤ 64 KB/tab`, zero-spinner frame 0) |
| `dismissed.<media_key>` | `session` | `true` |

---

## 9. Phase 2 Acceptance Criteria (QA Matrix)

| ID | Verification Scenario | Pass Criterion |
|---|---|---|
| **Q-01** | YouTube watch page, 4K stream | Exactly 1 pill (`4K · n`); 0 overlap with visible player buttons across 20 hovers; hidden during pre-roll ads |
| **Q-02** | X / Reddit feed with 15 muted autoplaying videos | 0 pills at rest; at most 1 pill while hovering; popup lists only videos `≥ 15 s` |
| **Q-03** | Site profiles (YouTube, YT embed, Vimeo, Bilibili, Twitch) | 0 collisions with interactive player controls in selected slot |
| **Q-04** | Fast scroll on inline video (Strategy A & B) | Strategy A: `0 px` drift/frame; Strategy B: fades out during scroll, returns `≤ 200 ms` after stop |
| **Q-05** | Fullscreen playback (video & container fullscreen) | Pill re-promoted above fullscreen via `hidePopover/showPopover`, auto-hides after `2.5 s`, never covers subtitles |
| **Q-06** | Short-lived signed HLS manifest (`30 s` TTL, clicked at `60 s`) | Succeeds via inline `manifest_body` (≤ 384 KiB) passed in `media.probe` / `media.download` (falls back cleanly to `null` if > 384 KiB or serialized frame > 1 MiB) |
| **Q-07** | Intercepted `5 MB .zip` with Chrome "Ask where to save" enabled | No Save-As dialog; two-phase `prepare`→`cancel`→`commit` creates 1 PDM task; zero orphan entry in `chrome://downloads` |
| **Q-08** | `Alt+Click` on same `.zip` link | Chrome downloads natively with **0** native messages and **0** flicker |
| **Q-09** | `Shift+Alt+Click` on `http(s)` link | PDM captures cleanly; Chrome native download suppressed |
| **Q-10** | Widevine / FairPlay DRM video | Popover shows calm `This video is protected` block; no send possible; zero console errors |
| **Q-11** | Contrast audit over `#FFFFFF` and `#000000` video frames | All popover text `≥ 4.5:1`; Windows `forced-colors` renders crisply |
| **Q-12** | Daemon stopped mid-session + SW crash mid-handoff | Popup shows `PDM isn't running · Start PDM`; interception falls back cleanly to Chrome; mid-handoff crash reconciles via `intercept.status` |
| **Q-13** | Strict CSP + Trusted Types (`require-trusted-types-for 'script'`) | Pill renders with zero CSP violations and zero `innerHTML` calls |
| **Q-14** | Windows multi-layout keyboard (`Alt+Shift+D` 50×) | Command triggers reliably; rebinding link in onboarding verified |
| **Q-15** | Hostile page removing `pdm-sniffer` repeatedly | Re-appended `≤ 3×/min` then backs off cleanly; toolbar popup remains functional |
| **Q-16** | 120-video feed stress test | Content script main-thread time `≤ 2 ms/frame` during scroll; zero long tasks `> 50 ms` |
