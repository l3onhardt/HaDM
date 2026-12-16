export const glass = `
:host { all:initial; position:fixed; z-index:2147483647; pointer-events:none; color-scheme:dark; font: 13px/1.5 "Segoe UI", "Microsoft YaHei", system-ui, sans-serif; color:#f8fbff; }
* { box-sizing:border-box; }
[hidden] { display:none !important; }
.glass { pointer-events:auto; background:linear-gradient(130deg,#283750ed,#101a2be6); backdrop-filter:blur(22px) saturate(155%); border:1px solid #e6f4ff40; box-shadow:inset 0 1px #ffffff18,0 6px 24px #02071940,0 2px 6px #02071924; border-radius:17px; }
button,select,summary { font:inherit; color:inherit; cursor:pointer; }
button { border:0; border-radius:8px; padding:8px 10px; text-align:left; background:transparent; }
button:hover,summary:hover { background:#ffffff19; }
button:focus-visible,summary:focus-visible { outline:2px solid #82cdff; outline-offset:-2px; }
button:disabled { opacity:.65; cursor:progress; }
small { color:#cad7ec; font-size:12px; }
strong { overflow-wrap:anywhere; display:-webkit-box; -webkit-line-clamp:2; -webkit-box-orient:vertical; overflow:hidden; font-size:14px; }
@media (prefers-reduced-motion: reduce) { * { transition:none !important; } }
`;

export const pillStyles = glass + `
.bar { position:fixed; height:36px; border-radius:11px; display:flex; opacity:.76; transition:opacity .18s ease; overflow:hidden; touch-action:none; user-select:none; white-space:nowrap; }
.bar.quiet { opacity:.48; }
.bar:hover,.bar:focus-within,.bar.open { opacity:1; }
.bar button { font-weight:600; padding:0 12px; border-radius:0; }
.bar button+button { border-left:1px solid #ffffff36; padding:0 11px; font-size:15px; }
.bar button:first-child::first-letter { color:#91e4ff; }
.pop { position:fixed; width:min(340px,calc(100vw - 16px)); max-height:calc(100dvh - 16px); display:flex; flex-direction:column; padding:14px 6px 8px; }
header { padding:0 10px 11px; border-bottom:1px solid #ffffff24; }
header small { display:block; margin-top:4px; }
.pop-body { min-height:0; overflow-y:auto; overscroll-behavior:contain; scrollbar-width:thin; padding:6px; }
.pop button { display:block; width:100%; overflow-wrap:anywhere; }
.best { color:#a0eaff; background:#56bdff1f; font-weight:600; }
label, summary, .hint { display:block; padding:7px; color:#d5e0f0; border-radius:7px; }
summary { display:list-item; }
label { display:flex; align-items:center; gap:7px; }
select { max-width:80%; background:#213249; border:1px solid #ffffff38; border-radius:6px; padding:4px; }
input { accent-color:#59c5ff; }
section { border-top:1px solid #ffffff24; margin-top:5px; padding-top:7px; }
section small { padding-left:9px; }
`;
