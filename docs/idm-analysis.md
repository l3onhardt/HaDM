# IDM v6.43b18 Behavior, Protocol & Browser-Integration Analysis

**Target Inspected:** `C:\Program Files (x86)\Internet Download Manager` (Product/File Version `6.43.18.3`, Chrome Extension `IDMGCExt.crx` v6.43.1 MV3, Edge Extension `IDMEdgeExt.crx` v6.43.1 MV2)  
**Purpose:** Architecture- and protocol-level reference to guide PDM's Rust daemon (`pdm-daemon`), streaming engine (`pdm-media`), and Chromium MV3 extension (`extensions/pdm-browser`).

---

## Executive Summary

IDM v6.43's browser integration is an evolutionary patchwork bridging a 20-year-old Win32 core (`IDMan.exe`) to modern Chromium Manifest V3:

1. **Heavy Legacy Footprint:** The install folder ships **5 kernel drivers** (`idmwfp32/64/AA.sys`, `idmtdi32/64.sys`), global network/keyboard hooks (`IDMNetMon64.dll`, `idmmkb.dll`), native Win32 floating-panel overlays (`idmbrbtn64.dll`), and IE/broker shims (`IEMonitor.exe`, `idmBroker.exe`, `IDMIECC64.dll`).
2. **MV3 Workarounds:** Because MV3 removed `webRequestBlocking`, IDM pairs passive `webRequest` observers with `downloads.onCreated` + `downloads.onDeterminingFilename` (pause -> ask IDM -> cancel or resume) and injects a page-world script (`document.js`) that hooks `XMLHttpRequest` and `fetch` to tag and tee manifest/player responses back to the service worker.
3. **Win32 Overlay vs. In-Page UI:** IDM does **not** render its "Download this video" panel in HTML/CSS. Instead, `content.js` tracks `<video>`/`<audio>` bounding rects and streams screen-space coordinates over IPC so `idmbrbtn64.dll` can position a Win32 overlay window on top of the browser.
4. **Custom Framing & Split Media Stack:** Extension-to-IDM IPC uses a custom ASCII-framed protocol (`MSG#seq#type#sub#flags:...;`) over WebSocket (`127.0.0.1:1001` / `0.1.0.1:1001`) with Chrome Native Messaging (`IDMMsgHost.exe` -> named pipe `\\.\pipe\IDMNetworkMonitor.*`) as fallback. Streaming manifests are split: `IDMVMPrs64.dll` handles **MPEG-DASH (`.mpd`)** via embedded `libxml2`, `IDMan.exe` handles **HLS (`.m3u8`)** and **HDS (`.f4m`/`.f4f`)**, and `idmvconv.dll` (`IDMmkvlib0.1`) performs custom C++ remuxing.

---

## 1. Browser Extension Architecture (`IDMGCExt.crx` & `IDMEdgeExt.crx`)

### 1.1 Packaging, Manifest & MV3 vs. MV2 Differences

Both `.crx` files use **CRX3** (`Cr24`, version `3`, 1308-byte protobuf header before the `PK\x03\x04` ZIP payload).

| Aspect | `IDMGCExt.crx` (Chrome, MV3) | `IDMEdgeExt.crx` (Edge, MV2) |
| :--- | :--- | :--- |
| Manifest / Min Version | MV3 (`minimum_chrome_version: 109.0`), v6.43.1 | MV2, v6.43.1 |
| Background Execution | `background.service_worker = background.js` (56.5 KB) | Persistent background page `background.js` (54.0 KB) |
| Content Script | `content.js` (29.1 KB), `*://*/*`, `all_frames: true`, `run_at: document_start` | `content.js` (27.9 KB), `http/https/ftp/file`, `all_frames: true`, `run_at: document_start` |
| Page-World Injection | `web_accessible_resources`: `document.js`, `debug.js`, `captured.js`, `captured.html` (`use_dynamic_url: false`) | `web_accessible_resources`: `captured.html` |
| Blocking Mechanism | Passive `webRequest` + `downloads.onCreated` / `onDeterminingFilename` + `declarativeNetRequest` session rules | `webRequestBlocking` (`["blocking"]` on `onBeforeRequest`, `onBeforeSendHeaders`, `onHeadersReceived`) |
| Script Injection API | `chrome.scripting.executeScript` | `chrome.tabs.executeScript` |
| Core Permissions | `scripting`, `tabs`, `cookies`, `contextMenus`, `webNavigation`, `webRequest`, `declarativeNetRequest`, `downloads`, `downloads.shelf`, `downloads.ui`, `management`, `storage`, `proxy`, `nativeMessaging`, `<all_urls>` | Same minus `scripting`, `declarativeNetRequest`, `downloads.ui`; plus `webRequestBlocking` |
| Optional Permissions | `notifications`, `system.display` (DPI zoom factor) | `notifications`, `system.display` |

### 1.2 Download Interception Hooks (`webRequest` + `downloads` + `DNR`)

In MV3 (`IDMGCExt`), `background.js` registers listeners dynamically once the handshake completes (`Bb` -> `Nb`):

1. **Passive `webRequest` Tracking:**
   - `onBeforeRequest` (`requestBody`) for `*://*/*` across `main_frame`, `sub_frame`, `object`, `image`, `xmlhttprequest`, `media`, `other` (and `ftp://*/*` for frames).
   - `onBeforeSendHeaders` (`requestHeaders`, `extraHeaders`) — strips internal `Accept` correlation tags, reads `Referer`, evaluates URL capture rules (`Gc`).
   - `onHeadersReceived` (`responseHeaders`) — extracts `Content-Type`, `Content-Disposition`, `Content-Length`, `Client-Protocol`/`Alternate-Protocol` (`quic`), status codes (`200`/`206`/`304`/3xx redirects), and evaluates media/download classification (`Hc`).
   - `onResponseStarted`, `onCompleted`, `onErrorOccurred` — dispatches media detections (`X(this, 4, req)` / `X(this, 5, req)`) and cleans up tracked request objects (`this.i`).
2. **MV3 Active Download Takeover (`chrome.downloads`):**
   - Suppresses Chrome's bottom download shelf via `downloads.setShelfEnabled(false)` (when `setUiOptions` is not used).
   - `downloads.onCreated` (`qb`): matches `finalUrl`/`url` against active `webRequest` records within a `< 50 ms` `startTime` window, links `item.request = req`, checks per-tab disabled state (`this.o[tabId]`), and **immediately calls `downloads.pause(id)`** to stop browser I/O while waiting for IDM.
   - `downloads.onDeterminingFilename` (`rb`): checks modifier keys (`sa` force / `Ha` bypass), extension allowlist (`j[1]`), excluded hosts (`j[9]`), and excluded URLs (`j[19]`). Sends `MSG` type `13` (flags `129` = expects ACK + download item) to IDM and returns `true` (keeping Chrome's filename callback pending).
   - When IDM replies to `MSG` type `13`: if accepted (`e == 3`), extension calls `downloads.cancel(id)`; otherwise calls the saved `suggest()` callback and `downloads.resume(id)`.
3. **`declarativeNetRequest` Session Rules (`Mb`):**
   - For patterns in `j[17]` (IDM registration/special links), installs dynamic session redirect rules rewriting `main_frame` to `chrome-extension://<id>/captured.html?register=1#\0`, which triggers `idmreg:` via `captured.js` and navigates `history.back()`.
4. **Keyboard & Mouse Modifier Overrides:**
   - `content.js` hooks `keydown`/`keyup` for `{16: Shift, 17: Ctrl, 18: Alt, 45: Ins, 46: Del}` (`va = {16:1, 17:2, 18:4, 45:8, 46:16}`) and primary `mousedown`/`mouseup` (`128`), sending key-state transitions (`[31, keyCode, down]`, `[32, btn, down]`) to `background.js`.
   - `background.js` compares the bitmask against IDM-pushed masks `j[-32]` (force capture -> `this.sa`) and `j[-33]` (bypass IDM -> `this.Ha`).

### 1.3 Media, Video, HLS & DASH Sniffing Heuristics

IDM runs a three-stage classifier (`Fc` -> `Gc` -> `Hc`) plus page-world API hooking and site-specific extractors:

#### Stage A: Request & Response Classification (`Fc` / `Gc` / `Hc`)
- **Stage 1 (`Fc`, `onBeforeRequest`):** Rejects if bypass key held, tab disabled, integration off, host matches `j[9]`, or URL matches `j[19]`.
- **Stage 2 (`Gc`, `onBeforeSendHeaders`):** Runs dynamic regex table `j[18]` pushed by IDM. Rules carry single-letter flags `[GPTSDVACRHX]`:
  - `G`/`P`: match `GET`/`POST` only; `V`/`A`/`C`: video/audio/caption media match; `H`: hide/suppress; `S`: subresource allowed; `X`: exclude; `D`: HTTPS-only; `T`: extract extension from URL path; named capture groups `<F:...>` (filename) and `<T:...>` (type/extension).
- **Stage 3 (`Hc`, `onHeadersReceived`):**
  - Only processes HTTP `200`, `206`, `304` (3xx redirects are forwarded as type-6 redirect updates).
  - Resolves file extension from: (1) `Content-Disposition` `filename*=` (RFC 5987 UTF-8) / `filename=` or `Content-Type` `name=`, (2) URL path basename, (3) built-in ~100-entry MIME-to-extension table `Aa`.
  - **Streaming Manifest & Fragment Triggers:**
    - Resolved extension `M3U8`, `MPD`, or `F4M` -> sets `b.m = 1` (manifest capture mode; notifies IDM with action `5`).
    - Resolved extension `F4F` with filename ending in `Seg1-Frag1`, `Seg1-Frag2`, or containing `Seg1-Frag2_` -> sets `b.m = -1` (Adobe HDS binary bootstrap fragment capture).
    - `ASF` streams with `Content-Length <= 102400` or `Server: DCLK-AdSvr` are explicitly discarded as ads.
    - Direct media files matching `j[3]` (video/audio media extensions) and not excluded by `j[4]` or `j[11]` (disabled panel sites) trigger action `2` (media candidate -> notify IDM -> trigger floating panel).

#### Stage B: Page-World `XMLHttpRequest` & `fetch` Hooking (`document.js`)
Because MV3 `webRequest` cannot inspect HTTP response bodies, IDM injects `document.js` into the page's MAIN world via `<script src="chrome-extension://.../document.js">` (loaded on demand when IDM pushes site rules in `MSG` type `18`):

- `content.js` and `document.js` communicate via `window.postMessage` using numeric tags `1229212977`–`1229212983` and a pipe-delimited API list encoded in ROT13 (`Ya`, `$a`, `ab` in `background.js` decoding to `XMLHttpRequest|open|send|setRequestHeader|upload|loadend|responseText|fetch|headers|body|text|json|getReader|pipeThrough|Headers|accept|*/*|application/vnd.t1c|Response|url|get|tee|read|blob|arrayBuffer|bytes|getOwnPropertyDescriptor|defineProperty|clone|length`).
- **Correlation Tagging:** When an XHR or `fetch` URL matches the site's manifest/API regex `M`:
  - `document.js` appends a synthetic MIME token to the `Accept` header: `application/vnd.t1c.pxr-<portId>-<seq>` (XHR) or `application/vnd.t1c.pfm-<portId>-<seq>` (fetch).
  - `background.js` strips this token in `onBeforeSendHeaders` (`hb` regex) and indexes the `webRequest` object by `<portId>-<seq>`.
  - When the response resolves in the page, `document.js` reads `responseText` or tees the `ReadableStream` (`body.tee()` -> `TextDecoder("utf-8")`), runs extractor regex `ka`, and sends the body back (`1229212980` -> `content.js` `[36]` -> `MSG` type `16`).
- **Fallback Cache Re-Fetch (`bc()` in `content.js`):** When IDM requests a manifest/segment body (`MSG` type `13` reply with `g == 5`) that wasn't captured via `document.js`, `background.js` sends `[19, reqId, mode, url, method, headers, body]` to `content.js`, which runs `fetch(url, { cache: "force-cache", priority: "high", headers + "Accept: application/vnd.t1c.int-<reqId>" })` inside the page origin and posts the text/bytes back as `MSG` type `16`.

#### Stage C: Dynamic Site-Specific Extractors (`I[1..6]`)
IDM pushes per-domain extractor configs (`MSG` type `18`) with a compact DOM query DSL (`$>` `querySelector`, `$<` `closest`, `$|` first match, `$&` chained `MutationObserver` watch, `$*` `querySelectorAll`, `$=` attribute/property read, `$@` `textContent`):
- **Slot 1 (YouTube / YT Music):** Extracts `ytcfg.set` (`STS`, `DATASYNC_ID`, `LOGGED_IN`, `EOM_VISITOR_DATA`, `VISITOR_DATA`, `PLAYER_JS_URL`, `SESSION_INDEX`), fetches `player.js` to extract signature/n-param transform snippets (`$a`, `ab`, `bb`), tracks `ytmusic-player video` / `#song-image img`, and posts metadata via `MSG` type `19`.
- **Slot 2 (Facebook Watch):** Observes `div#watch_feed` / `div[role="main"]` mutations to map `<video>` nodes to post URLs and `poster` attributes.
- **Slot 3 (Vimeo):** Matches `player.vimeo.com/video/<id>` and watches `div.player` -> `div.vp-video` -> `div.vp-telecine`.
- **Slot 4 (Instagram):** Watches modal/feed containers and queries React Fiber properties (`*.return.return.memoizedProps.coreVideoPlayerMetaData.videoFBID`) via `document.js` (`1229212981`).
- **Slot 5–6:** Generic script/tag extractors.

### 1.4 Floating Download Panel Trigger Logic

IDM's "Download this video" panel is **not an injected DOM overlay**—it is a native Win32 floating window (`idmbrbtn64.dll` / `IDMan.exe`) driven by real-time geometry messages from the extension:

1. **Window & Chrome-Offset Calibration (`background.js`):**
   - Tracks `windows.onCreated`, `onBoundsChanged`, `onFocusChanged`, `onRemoved`, and `tabs.onActivated`.
   - Computes browser chrome inset (`d.h` border width, `d.I` toolbar/tab-strip height = `window.height - tab.height - 2*border`, clamped `[40, 150]` px on Chromium) and DPI zoom factor (`system.display.getInfo` + `window.devicePixelRatio`), sending updates via `MSG` types `6` and `7`.
2. **DOM Media Element Resolution (`Tb()` in `content.js`):**
   - Queries `video, audio, object, embed` (ignoring `text/*`, `image/*`, and non-Flash `<embed>`).
   - Selection priority: (1) element matched by tracked URI/ID or exact `src`/`<source>` URL (deprioritizing `object-fit: cover` background videos), (2) `document.activeElement` or `document.elementFromPoint(lastMouseUpX, lastMouseUpY)`, (3) URL matching `Referer`, (4) largest visible element with reasonable aspect ratio (`width * 1.35 > height && width < height * 3`), (5) fallback hidden `<video>`.
3. **Continuous Geometry & Occlusion Tracking (`P()`, `Lb()`, `Yb()`):**
   - Attaches **`MutationObserver`** (`style` + parent `childList`), **`ResizeObserver`**, and **`IntersectionObserver`** (`threshold: 0.2`) to each tracked media element (debounced 200 ms).
   - Checks occlusion via `document.elementsFromPoint()` at the element's upper-center point (`Lb()`): if an opaque element covers it, marks `a.J = true` and hides the panel.
   - Detects sticky `position: fixed` top headers via `elementsFromPoint(0, 0)` (`Yb()`) so the Win32 panel avoids colliding with site navbars (`MSG` type `21`).
   - Walks parent `iframe` chains (`ic()` / `hc()`) to accumulate frame offsets and clip against parent viewport bounds.
4. **Trigger Sequence:**
   - Media request detected (`Hc` -> action `2`) -> `background.js` sends `MSG` type `13` (`b=4`) -> IDM replies with `MSG` type `12` (`m=4`) -> `Ac()` queries `content.js` (`[15, ...]`) -> `content.js` returns element rect `[l, t, r, b, zoom]` + title -> `background.js` sends `MSG` type `9` (panel coordinates) and `MSG` type `8` (hide/suspend/destroy on tab switch, scroll, fullscreen, or element removal).
   - Text-selection floating panel ("Download selected links") follows the same pattern via `zc()` (`mouseup` with non-collapsed selection -> `[26, x, y, scale]` -> `Db()` link scan -> `MSG` type `10`).

### 1.5 Headers, Cookies, POST Body, Proxy & Title Collection

| Metadata | Collection Mechanism in `IDMGCExt` |
| :--- | :--- |
| **Request Headers** | Captured in `onBeforeSendHeaders` (`extraHeaders`), serialized as `Name: Value\r\n` (`Kc()`, handling both string `value` and `Uint8Array` `binaryValue`). |
| **Response Headers** | Captured in `onHeadersReceived` (`responseHeaders`), same serialization. |
| **Cookies** | `chrome.cookies.getAll({ url, firstPartyDomain })` serialized as `k1=v1; k2=v2` (`V()`). Supports persistent-only filtering (`session: false` when `flags & 16`) and on-demand host queries (`MSG` type `24`). |
| **POST Body** | Captured in `onBeforeRequest` (`requestBody`): preserves raw `ArrayBuffer` chunks (`requestBody.raw`) or reconstructs `requestBody.formData` as `application/x-www-form-urlencoded` or `multipart/form-data` (`Bc()`). Also preserves pre-redirect `originalUrl` (`17`), `originalHeaders` (`18`), and `originalPostBody` (`19`). |
| **Proxy Settings** | `chrome.proxy.settings.get` + `onChange` (`bb()`): encodes `direct` (`2`), `auto_detect` (`3`), `system` (`4`), `pac_script` URL (`5`) or inline JS (`6`, transpiling `let` -> `var` for legacy JS proxy engine `oldjsproxy.dll`), and `fixed_servers` single (`7`) or per-scheme (`8`) + bypass list. |
| **Title / Filename** | Priority: (1) site-specific selector (`Oa`), (2) `operadetachedviewtitle`, (3) `window.top.document.title`, (4) `<meta property="og:title">`, stripping leading `(N)` badges, `▶` icons, and ` - SiteName` suffixes; for direct links, `Content-Disposition` (`filename*` RFC 5987 preferred over `filename`), `<a download>` attribute (`[39]`/`[18]`), or URL basename. |

---

## 2. `IDMMsgHost.json` & Native Messaging / Wire Protocol

### 2.1 Native Messaging Host Manifests & IPC Bridge

**`IDMMsgHost.json` (Chromium/Edge):**
```json
{
    "name"               : "com.tonec.idm",
    "description"        : "Internet Download Manager extension helper",
    "type"               : "stdio",
    "allowed_origins"    : [
        "chrome-extension://ngpampappnmepgilojfohadhhmbhlaek/",
        "chrome-extension://llbjbkhnmlidjebalopleeepgdfgcpec/"
    ],
    "path"               : "IDMMsgHost.exe"
}
```
(`IDMMsgHostMoz.json` uses the same `name`/`path` with `allowed_extensions: ["mozilla_cc3@internetdownloadmanager.com"]`.)

**Dual Transport with Cyclic Fallback (`Ba()` in `background.js`):**
On startup or disconnect, the extension cycles across 3 transports (`attempt % 3`, backing off `5s * cycle` up to 120 cycles):
1. `ws://127.0.0.1:1001/?cid=<clientId>&rnd=<rand>` (subprotocol `plugin.v3.internetdownloadmanager.com`, 1.5 s connect timeout)
2. `ws://0.1.0.1:1001/?cid=<clientId>&rnd=<rand>` (fallback loopback intercepted by IDM's WFP/TDI driver)
3. `chrome.runtime.connectNative("com.tonec.idm")` -> spawns `IDMMsgHost.exe` (39 KB).

**`IDMMsgHost.exe` Internals:** Bridges Chrome's 4-byte length-prefixed stdin/stdout Native Messaging stream to `IDMan.exe` via Windows Named Pipe `\\.\pipe\IDMNetworkMonitor.<...>` synchronized with `Local\IDMEventMonitor` (`CreateEventW`, `CreateSemaphoreW`, `OpenMutexW`, `GetNamedPipeServerProcessId`), bootstrapping the monitor via `idmcmd://startnetmon/` if offline and sending `MSG#0#17#1#0:9:` on pipe connect.

### 2.2 Wire Protocol Framing (`qb` Codec)

IDM does **not** use structured JSON objects. Every message—whether sent as a binary `Blob` over WebSocket or as a single JSON string via `port.postMessage(str)` over Native Messaging—uses a custom ASCII length-prefixed framing grammar:

```text
MSG#<seq>#<type>#<subtype>#<flags>[:<num0>:<num1>...][,<fieldId>=<encodedValue>...];
```

| Value Type | Wire Encoding | Notes |
| :--- | :--- | :--- |
| Integer / Float | `<digits>` | Bare number (booleans encoded as `1` or `0`) |
| UTF-8 String | `<utf8ByteLen>:<string>` | Byte length computed via `rb()` (UTF-8 byte count, not UTF-16 code units) |
| Binary (WebSocket) | `<byteLen>/<rawBytes>` | Uses `:` on legacy protocol `< 99` |
| Binary (Native Messaging, proto ≥ 99) | `<base64Len>%<base64>` | Base64-encoded so binary POST bodies survive JSON UTF-8 stdio |
| Frame Terminator | `;` | Multiple frames can be concatenated in a single stream buffer |

### 2.3 Message Type Catalog (`<type>`)

| Type | Direction | Purpose |
| :---: | :---: | :--- |
| `0` | Ext -> Host | Keepalive heartbeat (15 s idle timer when host proto `< 97`) |
| `1` | Both | ACK / Response correlated via positional `arg[0] = requestSeq` (when `flags & 1` set) |
| `2` | Ext -> Host | Handshake init: protocol version `113`/`93`, browser code (`1031`/`1028`), MV version, `clientId`, brand/version (`112`/`113`), locale (`116`) |
| `3` | Host -> Ext | Handshake ACK: negotiated protocol version (`this.P`), IDM build version, client ID, DPI/scale |
| `4` | Host -> Ext | Config & rule push: modifier key masks (`e[0]`/`e[1]`), flags (`-1`, `-5`, `-6`, `-8`, `-9`, `-10`), extension/host/URL regexes (`1..4`, `9..12`, `17..21`), ROT13 hook table (`23`) |
| `5` / `6` / `7` | Ext <-> Host | Browser window close (`5`), register (`6`), and viewport/chrome geometry update (`7`) |
| `8` / `9` | Ext <-> Host | Floating download panel hide/destroy (`8`) and screen-space bounding-box update (`9`) |
| `10` / `11` | Ext <-> Host | Text-selection floating panel show (`10`) and user click callback (`11`) |
| `12` | Host -> Ext | Media URL verification / floating panel placement request (`m=4` triggers DOM lookup `Ac()`) |
| `13` | Ext -> Host | Core HTTP/download capture event (`g[5]`: `1`=beforeRequest, `2`=headersReceived/downloadItem, `3`=forced, `4`=mediaStarted, `5`=manifestStarted, `6`=redirect) |
| `14` / `15` | Ext -> Host | Context-menu single download (`14`) and batch "Download all/selected links" group header (`15`) |
| `16` | Ext -> Host | Captured response body / manifest text / inline `<script>` payload (`field 115`) |
| `18` | Host -> Ext | Site-specific extractor rules & DOM selector DSL push (`I[1..6]`) |
| `19` | Ext -> Host | Site-specific extracted metadata (e.g., YouTube `STS`, `VISITOR_DATA`, `player.js` transform functions) |
| `20` | Host -> Ext | On-demand browser proxy query |
| `21` | Ext -> Host | Active page title (`110`), title source score (`128`), page zoom, fixed-header height |
| `22` | Host -> Ext | Trigger desktop browser notification (`130` title, `131` message) |
| `23` | Ext -> Host | Proactive DOM media element registration (`132` src, `133` synthetic `idmrs://` URI, `134` video ID) |
| `24` | Host -> Ext | On-demand cookie lookup for URL (`field 6`) -> replies via `MSG` type `1` with `field 51` |
| `100` | Host -> Ext | Echo / diagnostics |

### 2.4 Key Numeric Field IDs

`2`: Remote IP · `4`: Resolved extension · `6`: Target URL · `7`: Top-level page URL · `8`: Bitflags (IPv4=`1<<25`, IPv6=`1<<22`, QUIC=`1<<21`, POST=`512`, media=`256`, force=`2048`) · `11`: Request headers · `12`: HTTP status line · `13`: Response headers · `14`: POST body · `17`: Pre-redirect URL · `18`: Pre-redirect request headers · `19`: Pre-redirect POST body · `50`: Referer · `51`: Cookie header · `54`: User-Agent · `56`: Pre-redirect Cookie · `100`: Filename · `101`: Media title · `102`: Link description · `103`: `totalBytes` · `110`: Document title · `115`: Captured response/manifest body · `121`/`122`: Proxy config · `127`: MIME type · `128`: Title confidence priority · `129`: Response TTFB (ms) · `132`–`134`: DOM element src / `idmrs://` URI / platform video ID.

---

## 3. Exclusions (`defexclist.txt`) & File-Type Classification (`IDMFType.dat`)

### 3.1 `defexclist.txt` Analysis (89 Rules)

`defexclist.txt` is a newline-delimited wildcard URL blocklist (3,725 bytes) merged with user exclusions and pushed to the extension as regex `j[19]`. Its 89 entries fall into five functional buckets:

| Category | Examples from `defexclist.txt` | Why Excluded |
| :--- | :--- | :--- |
| **OS, Browser & CDM Updates** | `*.download.windowsupdate.com/*`, `msedge.b.tlu.dl.delivery.mp.microsoft.com/filestreamingservice/files/*`, `*.gvt1.com/edgedl/widevine-cdm/*.zip`, `ciscobinary.openh264.org/*.zip`, `*.internetdownloadmanager.com/updates/*/idmupdt.exe*` | Background system/component updates must never be hijacked |
| **Web App UI & Notification Audio** | `*.gstatic.com/*/sounds/*.mp3`, `web.whatsapp.com/res/*.mp3`, `swx.cdn.skype.com/assets/*/audio/*.m4a`, `youtube.com/s/search/audio/*.mp3`, `static.ak.fbcdn.net/*.mp3`, `pc.xuexi.cn/.../asset/*.mp3` | Short UI chimes would spam the media panel or trigger unwanted downloads |
| **Session-Bound Dynamic Documents** | `compiles.overleaf.com/project/*/output/output.pdf?*`, `lookaside.fbsbx.com/file/*.pdf?token=*`, `sso-f.orange.fr/omoi_erb/facture/v1.0/pdf?*`, `*.nic.in/*/*/*.php`, `*.teletalk.com.bd/admitcard/card.php` | One-time token / in-browser PDF preview endpoints break if re-fetched out-of-band |
| **Decorative Hero / Ad Videos** | `bing.com/api/shopping/v1/ux/images/autoApply/*.mp4`, `cdn.thegameawards.com/frontend/video/tga*.mp4`, `ad.yieldmanager.com/st?*` | Auto-playing UI loops and ad beacons |
| **Historical Legacy Clutter (~50% of list)** | `sonyericsson.com`, `meebo.com`, `farmville.com`, `zynga.com`, `playfish.com`, `myspacecdn.com`, `macromedia.com`, `verycd.com` | Unpruned rules dating back to ~2008–2012 |

### 3.2 Extension & MIME Classification (`IDMFType.dat` + `IDMFType64.dll` + `background.js`)

IDM uses a **two-layer classification system**:

1. **Extension-Side Fast Map (`Aa` in `background.js`):** ~100 MIME-to-extension entries spanning:
   - **Streaming manifests:** `application/vnd.apple.mpegurl` / `application/x-mpegurl` / `application/octet-stream-m3u8` (`M3U8`), `application/dash+xml` / `video/vnd.mpeg.dash.mpd` (`MPD`), `application/f4m+xml` / `video/f4m` (`F4M`), `application/vnd.yt-ump` (`UMP`).
   - **Media containers:** `video/mp2t` / `audio/mp2t` (`TS`), `video/mp4` (`MP4|M4V|M4S`), `audio/mp4` (`M4A|MP4|M4S`), `video/webm` / `audio/webm` (`WEBM`), `video/x-flv` (`FLV`), `video/f4f` (`F4F`), `video/quicktime` (`MOV`), `video/x-ms-wmv` (`WMV`), `audio/mpeg` (`MP3`), `audio/wav` (`WAV`).
   - **Subtitles:** `text/vtt` (`VTT|SRT`), `text/srt` / `application/x-subrip` (`SRT`), `application/ttml+xml` (`TTML|TTML2`), `application/ttaf+xml` (`DFXP`).
   - **Binaries/Archives/Torrents:** `EXE`, `MSI`, `ZIP`, `RAR`, `7Z`, `TAR`, `GZ`, `PDF`, `DOCX`, `TORRENT|BTT`.
2. **Host-Side Magic-Byte Sniffer (`IDMFType.dat` + `IDMFType64.dll`):**
   - `IDMFType.dat` (185,031 bytes) begins with a binary header (`count=5785` uint32, `0x00`, ASCII magic `"IDMFTYPE"`, version `1`/`2`, metadata/timestamp) followed by an encoded/compressed binary signature table (no plaintext ASCII or UTF-16 entries).
   - `IDMFType64.dll` (52 KB, `x:\Projects\FileType\x64\Release\IDMFType64.pdb`) exports exactly two functions: `IDMFileType` and `IDMExtensionForMimeType`. Its strings (`"Empty file"`, `"Very short file"`, `"Non-ISO extended-ASCII"`, `"Data"`, `"text/plain"`) confirm it is an embedded `libmagic`-style magic-byte file sniffer used by `IDMan.exe` to identify true file types when servers return `application/octet-stream` or omit extensions.

---

## 4. Streaming Manifest Parser (`IDMVMPrs64.dll`) & Container Muxer (`idmvconv.dll`)

### 4.1 `IDMVMPrs64.dll` Findings

- **Identity:** `Internet Download Manager Parser Module` (410,568 bytes, `X:\Projects\IDMVMPrs\Release_x64\IDMVMPrs64.pdb`).
- **Exports:** Statically links **`libxml2`** (630+ exported `xml*`/`html*` symbols) plus exactly **two IDM entry points**:
  - `GetMPDParserInfo`
  - `Parse1`
- **Format Scope (Verified via Strings):** `IDMVMPrs64.dll` is **exclusively an ISO/IEC 23009-1 MPEG-DASH (`.mpd`) XML parser**. It contains zero HLS (`#EXTM3U`/`#EXT-X-`), Adobe HDS (`F4M`), or SmoothStreaming (`ISM`) parser strings—those formats are sniffed by `IDMGCExt` (`M3U8`, `F4M`, `F4F`) and parsed directly inside `IDMan.exe`.
- **Supported MPEG-DASH Elements & Attributes:**
  - **Root / Timing:** `MPD` (`static` and `dynamic`/live), `mediaPresentationDuration`, `availabilityStartTime`, `availabilityEndTime`, `minBufferTime`, `minimumUpdatePeriod`, `timeShiftBufferDepth`, `suggestedPresentationDelay`, `maxSegmentDuration`, `maxSubsegmentDuration`, `profiles`.
  - **Hierarchy & Metadata:** `Period`, `AdaptationSet` (`mimeType`, `lang`, `segmentAlignment`, `subsegmentAlignment`, `bitstreamSwitching`, `startWithSAP`, `subsegmentStartsWithSAP`, `maximumSAPPeriod`, `Role`, `FramePacking`, `AudioChannelConfiguration`, `ContentProtection` with `schemeIdUri`), `Representation`, `SubRepresentation` (`bandwidth`, `codecs`, `width`, `height`, `frameRate`, `audioSamplingRate`), `BaseURL`, `ProgramInformation`, `Subset`.
  - **All Three DASH Addressing Modes:**
    - `SegmentBase` (`indexRange`, `indexRangeExact`, `Initialization`/`Initialisation`, `RepresentationIndex`)
    - `SegmentList` (`SegmentURL`, `media`, `mediaRange`, `sourceURL`, `range`)
    - `SegmentTemplate` (`media`, `initialization`, `startNumber`, `timescale`, `duration`, `presentationTimeOffset`, `SegmentTimeline`, template expansion for `RepresentationID`, `Number`, `Bandwidth`, `Time`).

### 4.2 Container Muxing Expectations (`idmvconv.dll`)

Container remuxing and audio+video track combining are implemented in `idmvconv.dll` (847,728 bytes, `S:\IDM_projects\convertMkv_latest\vc2008\Release_Dll\idmvconv.pdb`), a standalone custom C++ muxer (`IDMmkvlib0.1`) with **no FFmpeg dependency**.

**All 15 Exported Functions:**
- **MPEG-TS / HLS Remuxing:** `ConvertTsToMp4`, `ConvertTsToMp4_withProgress`, `ConvertTsAndAACToMp4_withProgress2`, `ConvertAACtoTS2`, `MuxTSAndAACToTS`, `MuxTSandTStoMP4`, `MuxTSandTStoMKV`
- **DASH / Adaptive Track Muxing:** `MuxMP4AndMKVToMKV`, `MuxMP4AndMKVToMKV_withProgress`, `MuxMKVAndMKVToMKV`, `MuxMKVAndMKVToMKV_withProgress`, `NormalizeWebmAudioStream_withProgress`
- **Legacy Flash:** `ConvertFlvToMp4`
- **Capability Probe:** `IsFormatSupported`, `IsFormatSupported2`

**Internal Architecture & Codec Support (from RTTI & Box/Tag Strings):**
- **Containers:** Custom parsers/writers for MPEG-TS (`ts::CPacket`, `CPacketPES`, Apple HLS ID3 `com.apple.streaming.transportStreamTimestamp`), ADTS AAC (`aac::CTagAAC`), FLV (`flv::CTagFlv`, `CVideoHeader`), ISO-BMFF/MP4 (`mp4::CTagMP4`, `CAtom`, `ftyp`=`isomiso2avc1mp41`, `moov`/`moof`/`mdat`, `tkhd`/`mdhd`/`hdlr`/`edts`/`esds`/`avcC`, sample tables `stts`/`ctts`/`stsc`/`stsz`/`stco`/`co64`/`stss`), and Matroska/WebM (`mkv::CTagMKV`, `CMuxer`, `IDMmkvlib0.1`).
- **Observed Codec IDs:** `V_MPEG4/ISO/AVC` (`avc1`), `V_AV1` (`av01`), `V_VP60`, `mp4v`, `flv1`, `A_AAC` (`mp4a`), `A_MPEG/L3` (`.mp3`).
- **Key Architectural Trade-off in IDM:** Because `idmvconv.dll` is a hand-rolled VC2008-era muxer, whenever adaptive streams pair non-MP4 codecs (e.g., VP9/AV1 video + Opus WebM audio, or MP4 video + WebM audio), IDM falls back to **MKV output** (`MuxMP4AndMKVToMKV` / `MuxMKVAndMKVToMKV`) and lacks clean support for modern edge cases (HEVC `hvc1`/`hev1` Dolby Vision boxes, Opus-in-MP4, EAC-3/AC-3, multi-language audio tracks, embedded WebVTT/TTML subtitles, and full CMAF fMP4 HLS + key rotation).

---

## 5. Concrete Recommendations for PDM (How to Beat IDM)

### 5.1 Zero Kernel Drivers & Zero Global DLL Injection
- **IDM's flaw:** Ships 5 `.sys` kernel drivers (`idmwfp*`, `idmtdi*`), global hook DLLs (`IDMNetMon*`, `idmmkb`), and native browser overlay DLLs (`idmbrbtn*`), risking BSODs, AV false positives, QUIC/HTTP3 downgrade issues, and heavy system pollution.
- **PDM design:** **100% userspace.** All browser integration runs through a lean MV3 extension (`extensions/pdm-browser`) talking to `pdm-native-host` over Chrome Native Messaging -> `pdm-daemon` via a per-user ACL-protected Windows Named Pipe (`\\.\pipe\pdm-daemon-<sid>`). No kernel drivers, no `127.0.0.1:1001` unauthenticated port exposure, no global hooks.

### 5.2 Clean In-Page Shadow DOM Floating Pill (Replacing Win32 Coordinate Hacking)
- **IDM's flaw:** Streams window bounds, chrome toolbar height guesses (`40–150 px`), DPI factors, and `elementsFromPoint` occlusion checks across IPC so `idmbrbtn64.dll` can float a Win32 HWND over Chrome—causing scroll lag, DPI drift, and z-order glitches.
- **PDM design:** Render the Apple-style glassmorphic Media Sniffer Pill **inside the page using a closed Shadow DOM** (with CSS `popover="manual"` / top-layer positioning where available), anchored directly to the `<video>` element via `ResizeObserver` + `IntersectionObserver`. Zero IPC needed for positioning, 60 fps scroll lock, crisp HiDPI scaling, and clean auto-collapse on fullscreen or mouse-leave.

### 5.3 Cleaner, More Accurate Sniffing & Interception
1. **Native MV3 `"world": "MAIN"` Script (No `<script>` Injection or ROT13 Hacks):** Declare a tiny, auditable MAIN-world observer in `manifest.json` (`"world": "MAIN"`, `"run_at": "document_start"`) that passively tees `fetch`/`XHR` responses whose URL or leading bytes match `#EXTM3U` or `<MPD` (catching extensionless/tokenized manifests IDM misses) and tracks `MediaSource` / `<video>` `currentSrc`. Pass discovered manifests via a scoped `CustomEvent` / `MessageChannel` to the isolated content script—no `Accept` header mutation (`application/vnd.t1c.*`) that can break strict CORS preflights!
2. **`Sec-Fetch-Dest`-Aware Filtering & Modern Exclusions:** Use `Sec-Fetch-Dest` (`document`, `audio`, `video`, `empty`) + response size/duration thresholds instead of IDM's 2008-era `defexclist.txt`:
   - Never hijack `Sec-Fetch-Dest: empty` unless it is an explicit streaming manifest (`.m3u8`/`.mpd`) or user-initiated.
   - Ignore UI audio clips (`audio/*` under 256 KB unless `Content-Disposition: attachment`).
   - Maintain a small, modern built-in exclusion list (Windows Update, Edge/Chrome component updaters, Widevine CDM, Overleaf/token-bound PDF viewers) plus user-editable domain/glob rules synced from `pdm-daemon`.
3. **Zero-Leak MV3 Download Handover:** Keep IDM's proven `downloads.onCreated` (immediate `pause`) + `downloads.onDeterminingFilename` (async wait for `pdm-daemon` decision -> `cancel` or `resume`) + `webRequest` metadata cache (headers, `Cookie`, `Referer`, `POST` body, redirect chain), plus `Alt`-hold bypass and `Ctrl+Shift`-force hotkeys.
4. **Pure-Rust File-Type Sniffing:** Replace `IDMFType.dat` + `IDMFType64.dll` with Rust's `infer` crate (magic-byte sniffing on the first 4 KB of the first chunk) + RFC 5987 `Content-Disposition` decoding + `mime_guess`.

### 5.4 Superior HLS / DASH Audio+Video Handling (`pdm-media`)
1. **Unified Pure-Rust Manifest Engine:** Handle both **HLS (RFC 8216)** and **MPEG-DASH (ISO/IEC 23009-1)** in one `pdm-media` crate:
   - **HLS:** Master & media playlists, `#EXT-X-MEDIA` separated audio & subtitle renditions (`AUDIO`, `SUBTITLES`), `#EXT-X-MAP` CMAF/fMP4 initialization segments, `#EXT-X-BYTERANGE`, `#EXT-X-KEY` (`AES-128` with per-segment IV and key rotation), `#EXT-X-DISCONTINUITY`, and live sliding-window recording.
   - **DASH:** `SegmentTemplate` (`$RepresentationID$`, `$Number$`, `$Time$`, `$Bandwidth$`, `SegmentTimeline` with `r` repeat counts), `SegmentList`, and `SegmentBase` (including ISO-BMFF `sidx` subsegment index parsing for byte-range fetching).
   - **DRM Transparency:** Explicitly detect `ContentProtection` (DASH) / `SAMPLE-AES` / `FairPlay` (HLS) and badge streams clearly as DRM-protected in the UI rather than silently failing or producing corrupted files.
2. **Smart Track Grouping & Pairing:** Present sniffed streams in the extension popover grouped by **video resolution + codec + frame rate** paired automatically with the best compatible audio track (and optional audio-only / subtitle-track selection), with accurate estimated total size (`bandwidth * duration / 8` or `HEAD` probe).
3. **Two-Tier Lossless Muxing:**
   - **Tier 1 (Zero-Dependency Pure-Rust Fast Path):** Lossless remux for the ~90% common cases—HLS MPEG-TS/fMP4 -> MP4 and DASH fMP4 video + fMP4 audio -> MP4 (rebuilding `moov`/`mdat` with 64-bit `co64` support and monotonic DTS/PTS normalization).
   - **Tier 2 (Auto-Detected / Managed `ffmpeg` Remux Path):** Stream-copy (`-c copy`) fallback for VP9/AV1+Opus, HEVC HDR10/Dolby Vision, AC-3/EAC-3, multi-audio tracks, and WebVTT/TTML soft-subtitle muxing into `.mp4` or `.mkv`, strictly lossless (never re-encoding unless the user explicitly asks).

### 5.5 Structured Versioned JSON IPC (Replacing `MSG#` Framing)
- Replace IDM's brittle positional `MSG#seq#type#sub#flags:...;` grammar with **versioned JSON** (`{"v": 1, "id": ..., "type": "...", "payload": {...}}`) over Chrome Native Messaging (`pdm-native-host` <-> `pdm-daemon` Named Pipe).
- Include full request replay fidelity in a single structured `DownloadCapture` payload: `url`, `final_url`, `method`, `headers`, `cookies`, `referrer`, `page_url`, `page_title`, `filename_hint`, `post_body_base64`, `mime_type`, `content_length`, and `stream_manifest` (inline manifest text when already captured in page context, avoiding expired one-time signed URLs!).
