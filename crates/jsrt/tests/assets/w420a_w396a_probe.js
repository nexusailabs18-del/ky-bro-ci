(function(){
  const out = {};
  const seen = new WeakMap();
  let nextId = 0;
  function idOf(o) {
    if (o === null) return 'null';
    if (typeof o === 'function') return 'fn:' + (o.name || '');
    if (typeof o !== 'object') return typeof o + ':' + String(o);
    if (typeof globalThis.__kyProbeGlobal !== 'undefined' && o === globalThis) return 'global';
    if (!seen.has(o)) seen.set(o, ++nextId);
    return 'obj#' + seen.get(o);
  }
  function ser(v) {
    const t = typeof v;
    if (v === undefined) return ['undef'];
    if (v === null) return ['null'];
    if (t === 'number') return ['num', Number.isFinite(v) ? v : String(v)];
    if (t === 'boolean' || t === 'string') return [t, v];
    if (t === 'function') {
      let s = '';
      try { s = Function.prototype.toString.call(v); } catch (e) { s = 'ERR:' + e.message; }
      let own = [];
      try { own = Object.getOwnPropertyNames(v).sort(); } catch (e) { own = ['ERR']; }
      let hasProto = false;
      try { hasProto = Object.prototype.hasOwnProperty.call(v, 'prototype'); } catch (e) {}
      return ['fn', v.name || '', v.length, s, own, hasProto];
    }
    if (Array.isArray(v)) { const a = []; for (let i = 0; i < v.length; i++) a.push(ser(v[i])); return ['arr', v.length, a]; }
    if (ArrayBuffer.isView(v)) { const a = []; for (let i = 0; i < v.length && i < 24; i++) a.push(v[i]); return ['view', v.constructor && v.constructor.name, a]; }
    if (t === 'object') {
      if (v instanceof Date) return ['date', String(v)];
      let s = '';
      try { s = Object.prototype.toString.call(v); } catch (e) { s = 'ERR'; }
      return ['obj', s, idOf(v)];
    }
    return [t, String(v)];
  }
  function desc(obj, key) {
    let d;
    try { d = Object.getOwnPropertyDescriptor(obj, key); } catch (e) { return ['ERR', e.message]; }
    if (!d) return null;
    return {
      enum: !!d.enumerable,
      conf: !!d.configurable,
      w: 'writable' in d ? !!d.writable : null,
      accessor: !!(d.get || d.set),
      getOwn: !!d.get,
      setOwn: !!d.set,
      get: d.get ? ser(d.get) : null,
      set: d.set ? ser(d.set) : null,
      value: 'value' in d ? ser(d.value) : null,
    };
  }
  function grab(objPath, obj, keys) {
    const r = {};
    if (!obj) { out[objPath] = ['MISSING']; return; }
    for (const k of keys) {
      let v;
      try { v = obj[k]; } catch (e) { v = ['THREW', e.name, e.message]; }
      let d = desc(obj, k);
      let st = obj[k] !== undefined ? (() => { try { return ser(obj[k]); } catch(e){ return ['ERR', e.message]; } })() : null;
      r[k] = { val: ser(v), desc: d };
    }
    out[objPath] = r;
  }
  // --- navigator core ---
  let nav = null; try { nav = globalThis.navigator; } catch (e) { out.navigator_err = String(e); }
  if (nav) {
    grab('navigator', nav, ['userAgent','platform','appVersion','appName','vendor','vendorSub','product','productSub','hardwareConcurrency','deviceMemory','maxTouchPoints','language','languages','webdriver','appCodeName','cookieEnabled','doNotTrack','onLine','pdfViewerEnabled','userAgentData','connection','plugins','mimeTypes']);
    out.nav_oscpu = ('oscpu' in nav) ? ser(nav.oscpu) : ['absent'];
    out.nav_tag = Object.prototype.toString.call(nav);
    out.nav_symtag_desc = desc(nav, Symbol.toStringTag);
    out.nav_plugins_list = nav.plugins ? (function(){ const a=[]; for (let i=0;i<nav.plugins.length;i++){ const p=nav.plugins[i]; a.push({name:p.name, filename:p.filename, description:p.description, length:p.length, m0: p[0] && {type:p[0].type, suffixes:p[0].suffixes, description:p[0].description}}); } return a; })() : null;
    out.nav_mimes_list = nav.mimeTypes ? (function(){ const a=[]; for (let i=0;i<nav.mimeTypes.length;i++){ const m=nav.mimeTypes[i]; a.push({type:m.type, suffixes:m.suffixes, description:m.description, ep: m.enabledPlugin && m.enabledPlugin.name}); } return a; })() : null;
    out.nav_plugins_proto = nav.plugins ? (Object.getPrototypeOf(nav.plugins) === (globalThis.PluginArray && PluginArray.prototype)) : null;
    out.nav_plugin_ctor_names = ['PluginArray','MimeTypeArray','Plugin','MimeType'].map(k => [k, typeof globalThis[k], globalThis[k] && globalThis[k].name]);
    out.nav_uach_brands = nav.userAgentData && nav.userAgentData.brands && (function(){const a=[];for(let i=0;i<nav.userAgentData.brands.length;i++){const b=nav.userAgentData.brands[i];a.push([b.brand,b.version]);}return a;})();
    out.nav_uach_fvl = nav.userAgentData && nav.userAgentData.fullVersionList && (function(){const a=[];for(let i=0;i<nav.userAgentData.fullVersionList.length;i++){const b=nav.userAgentData.fullVersionList[i];a.push([b.brand,b.version]);}return a;})();
    out.nav_uach_mobile = nav.userAgentData && nav.userAgentData.mobile;
    out.nav_uach_platform = nav.userAgentData && nav.userAgentData.platform;
    out.nav_uach_ghev = nav.userAgentData && typeof nav.userAgentData.getHighEntropyValues;
    out.nav_uach_frozen_brands = nav.userAgentData && Object.isFrozen(nav.userAgentData.brands);
    out.nav_conn = nav.connection && {effectiveType: nav.connection.effectiveType, downlink: nav.connection.downlink, rtt: nav.connection.rtt, saveData: nav.connection.saveData, tag: Object.prototype.toString.call(nav.connection)};
    // methods
    out.nav_methods = {};
    for (const m of ['javaEnabled','sendBeacon','vibrate','getBattery','getGamepads','requestMediaKeySystemAccess','requestMIDIAccess']) {
      out.nav_methods[m] = typeof nav[m] === 'function' ? { typeof: 'function', desc: desc(nav, m), str: ser(nav[m]) } : ['absent', typeof nav[m]];
    }
    out.nav_perm = nav.permissions ? {query_type: typeof nav.permissions.query, desc: desc(nav.permissions,'query'), str: ser(nav.permissions.query)} : null;
    out.nav_media = nav.mediaDevices ? { enum_type: typeof nav.mediaDevices.enumerateDevices, desc: desc(nav.mediaDevices,'enumerateDevices'), str: ser(nav.mediaDevices.enumerateDevices) } : null;
    // call sync methods
    try { out.nav_java = nav.javaEnabled(); } catch(e) { out.nav_java = ['THREW', String(e)]; }
    try { out.nav_beacon = nav.sendBeacon('x', 'y'); } catch(e) { out.nav_beacon = ['THREW', String(e)]; }
    try { out.nav_vibrate = nav.vibrate(1); } catch(e) { out.nav_vibrate = ['THREW', String(e)]; }
  } else { out.navigator = ['MISSING']; }
  // --- screen/window geometry ---
  let scr = null; try { scr = globalThis.screen; } catch(e) {}
  if (scr) {
    grab('screen', scr, ['width','height','availWidth','availHeight','availLeft','availTop','isExtended','colorDepth','pixelDepth','orientation']);
    out.screen_tag = Object.prototype.toString.call(scr);
    out.screen_orientation = scr.orientation && {type: scr.orientation.type, angle: scr.orientation.angle, frozen: Object.isFrozen(scr.orientation)};
  }
  let win = null; try { win = globalThis.window; } catch(e) {}
  if (win) {
    grab('window', win, ['innerWidth','innerHeight','outerWidth','outerHeight','screenX','screenY','devicePixelRatio','visualViewport','matchMedia','chrome']);
    out.window_tag = Object.prototype.toString.call(win);
    out.window_touch = ['ontouchstart','ontouchend','ontouchmove','ontouchcancel'].map(k => [k, k in win]);
    if (win.visualViewport) grab('visualViewport', win.visualViewport, ['width','height','scale','offsetLeft','offsetTop','pageLeft','pageTop']);
    // KYVELIX-W757A: `chrome.runtime` is ABSENT in Chrome 131 on a plain page
    // (measured: Object.keys(window.chrome) === ["loadTimes","csi","app"]), so
    // fp no longer fabricates it. The probe must tolerate the absence — the
    // identity comparison still sees ser(undefined) === ['undef'] in every
    // world, so W420A's DIFF 0 contract is unchanged.
    out.window_chrome = win.chrome && {
      keys: Object.keys(win.chrome), frozen: Object.isFrozen(win.chrome), runtime_frozen: Object.isFrozen(win.chrome.runtime),
      desc: desc(win, 'chrome'), app: win.chrome.app, rt: {sendMessage: ser(win.chrome.runtime?.sendMessage), connect: ser(win.chrome.runtime?.connect), getManifest: ser(win.chrome.runtime?.getManifest), getURL: ser(win.chrome.runtime?.getURL), id: win.chrome.runtime?.id},
      loadTimes: ser(win.chrome.loadTimes), csi: ser(win.chrome.csi)
    };
    if (typeof win.matchMedia === 'function') {
      out.mm = {
        desc: desc(win, 'matchMedia'), str: ser(win.matchMedia),
        dev: win.matchMedia('(device-width: 1920px)').matches,
        devh: win.matchMedia('(device-height: 1080px)').matches,
        res: win.matchMedia('(resolution: 1dppx)').matches,
        view: win.matchMedia('(min-width: 100px)').matches,
        dark: win.matchMedia('(prefers-color-scheme: dark)').matches,
        tag: Object.prototype.toString.call(win.matchMedia('(prefers-color-scheme: dark)'))
      };
    }
    // device metrics override
    let internal = globalThis[Symbol.for('kyvelix.internal')];
    if (internal && typeof internal.__kyvelix_set_device_metrics === 'function') {
      internal.__kyvelix_set_device_metrics({width: 1280, height: 720, deviceScaleFactor: 2, positionX: 10, positionY: 20, screenWidth: 1600, screenHeight: 900});
      out.metrics = {iw: win.innerWidth, ih: win.innerHeight, ow: win.outerWidth, oh: win.outerHeight, sx: win.screenX, sy: win.screenY, dpr: win.devicePixelRatio, sw: scr.width, sh: scr.height, saw: scr.availWidth, sah: scr.availHeight};
      internal.__kyvelix_set_device_metrics({width: 1920, height: 1080, deviceScaleFactor: 1, positionX: 0, positionY: 0, screenWidth: 1920, screenHeight: 1080});
    }
  }
  // --- timezone / intl ---
  out.date = {};
  try {
    const d = new Date(1704067200000); // 2024-01-01T00:00:00Z
    const d2 = new Date(1719792000000); // 2024-07-01T00:00:00Z
    out.date.tzoff_jan = d.getTimezoneOffset();
    out.date.tzoff_jul = d2.getTimezoneOffset();
    out.date.str_jan = String(d);
    out.date.str_jul = String(d2);
    out.date.locale_jan = d.toLocaleString();
    out.date.locale_date = d.toLocaleDateString();
    out.date.locale_time = d.toLocaleTimeString();
    out.date.desc = {};
    for (const m of ['getTimezoneOffset','toString','toLocaleDateString','toLocaleTimeString','toLocaleString']) out.date.desc[m] = desc(Date.prototype, m);
    out.date.strs = {gtzo: ser(Date.prototype.getTimezoneOffset), toStr: ser(Date.prototype.toString), tlds: ser(Date.prototype.toLocaleDateString), tlts: ser(Date.prototype.toLocaleTimeString), tls: ser(Date.prototype.toLocaleString)};
  } catch(e) { out.date.err = String(e); }
  out.intl = {};
  try {
    out.intl.type = typeof Intl;
    if (typeof Intl !== 'undefined') {
      out.intl.desc = desc(globalThis, 'Intl');
      out.intl.keys = Object.keys(Intl).sort();
      const dtf = new Intl.DateTimeFormat('en-US');
      out.intl.dtf_ro = dtf.resolvedOptions();
      out.intl.dtf_fmt = dtf.format(new Date(1704067200000));
      out.intl.dtf_fmt_parts = dtf.formatToParts(new Date(1704067200000));
      out.intl.dtf_proto_ro_desc = desc(Intl.DateTimeFormat.prototype, 'resolvedOptions');
      out.intl.dtf_proto_ro_str = ser(Intl.DateTimeFormat.prototype.resolvedOptions);
      out.intl.nf = new Intl.NumberFormat('en-US', {style:'currency', currency:'USD'}).format(1234.5);
      out.intl.collator = Intl.Collator('en-US').compare('a','b');
      out.intl.plural = Intl.PluralRules('en-US').select(1);
      out.intl.rtf = Intl.RelativeTimeFormat('en-US').format(-2, 'day');
      out.intl.lf = Intl.ListFormat('en-US').format(['a','b','c']);
      out.intl.canon = Intl.getCanonicalLocales(['en-US']);
      out.intl.svo_tz = Intl.supportedValuesOf('timeZone').slice(0, 40);
      out.intl.svo_cal = Intl.supportedValuesOf('calendar');
      out.intl.callable = Intl.DateTimeFormat('en-US').resolvedOptions().locale;
    }
  } catch(e) { out.intl.err = String(e); }
  // --- canvas / webgl ---
  try {
    out.canvas = {};
    // KYVELIX-W396A: force each canvas/WebGL subsystem's first touch BEFORE
    // descriptor sampling — the fingerprint surface is defined as the value
    // after first use (self-replacing getters become the same data props).
    try {{ const __warm = new HTMLCanvasElement(); __warm.getContext('2d'); __warm.getContext('webgl'); __warm.getContext('webgl2'); }} catch(e) {{ out.canvas_warm_err = String(e && e.stack || e); }}
    out.canvas.ctors = ['HTMLCanvasElement','CanvasRenderingContext2D','WebGLRenderingContext','WebGL2RenderingContext','OffscreenCanvasRenderingContext2D'].map(k => [k, typeof globalThis[k], globalThis[k] && globalThis[k].name]);
    out.canvas.protos = {};
    for (const [ctor, keys] of [
      ['HTMLCanvasElement', ['getContext','toDataURL','toBlob']],
      ['CanvasRenderingContext2D', ['fillRect','getImageData','putImageData','measureText']],
      ['WebGLRenderingContext', ['getParameter','getExtension','getSupportedExtensions','clearColor','readPixels']],
      ['WebGL2RenderingContext', ['getParameter']],
    ]) {
      const C = globalThis[ctor];
      out.canvas.protos[ctor] = C ? Object.fromEntries(keys.map(k => [k, desc(C.prototype, k)])) : null;
    }
    const cv = new HTMLCanvasElement();
    cv.width = 32; cv.height = 32;
    const ctx = cv.getContext('2d');
    out.canvas.ctx_type = ctx ? ctx.constructor && ctx.constructor.name : null;
    out.canvas.ctx_tag = ctx ? Object.prototype.toString.call(ctx) : null;
    if (ctx) {
      ctx.fillStyle = '#3366cc';
      ctx.fillRect(0, 0, 16, 16);
      const img = ctx.getImageData(0, 0, 32, 32);
      out.canvas.pixels = Array.from(img.data).slice(0, 24);
      out.canvas.pixels_nonzero = Array.from(img.data).filter(x => x !== 0).length;
      out.canvas.measure = ctx.measureText('hello');
      const url = cv.toDataURL();
      let h = 0; for (let i = 0; i < url.length; i++) h = ((h * 31) + url.charCodeAt(i)) >>> 0;
      out.canvas.url_len = url.length;
      out.canvas.url_prefix = url.slice(0, 30);
      out.canvas.url_hash = h;
      out.canvas.gid_str = ser(CanvasRenderingContext2D.prototype.getImageData);
      out.canvas.tdu_str = ser(HTMLCanvasElement.prototype.toDataURL);
      out.canvas.gc_str = ser(HTMLCanvasElement.prototype.getContext);
    }
    const gl = cv.getContext('webgl');
    if (gl) {
      out.webgl = {
        tag: Object.prototype.toString.call(gl),
        vendor: gl.getParameter(37445), renderer: gl.getParameter(37446),
        vendor2: gl.getParameter(7936), renderer2: gl.getParameter(7937),
        version: gl.getParameter(7938), glsl: gl.getParameter(35724),
        maxTex: gl.getParameter(0x0D33) && Array.from(gl.getParameter(0x0D33)),
        exts: gl.getSupportedExtensions(),
        extObj: gl.getExtension('WEBGL_debug_renderer_info'),
        extMissing: gl.getExtension('NO_SUCH_EXT'),
        gp_str: ser(WebGLRenderingContext.prototype.getParameter),
        ge_str: ser(WebGLRenderingContext.prototype.getExtension),
        gse_str: ser(WebGLRenderingContext.prototype.getSupportedExtensions),
      };
      gl.clearColor(0.2, 0.4, 0.6, 1);
      const px = new Uint8Array(4);
      gl.readPixels(0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, px);
      out.webgl.read = Array.from(px);
    }
    const gl2 = cv.getContext('webgl2');
    if (gl2) {
      out.webgl2 = {tag: Object.prototype.toString.call(gl2), version: gl2.getParameter(7938), glsl: gl2.getParameter(35724), vendor: gl2.getParameter(37445), renderer: gl2.getParameter(37446)};
    }
  } catch(e) { out.canvas_err = String(e && e.stack || e); }
  // --- fonts ---
  try {
    out.fonts = {
      win_list_type: typeof globalThis.__kyvelix_font_list,
      win_list_len: globalThis.__kyvelix_font_list && globalThis.__kyvelix_font_list.length,
      win_list_first: globalThis.__kyvelix_font_list && globalThis.__kyvelix_font_list[0],
      reg_type: typeof (globalThis[Symbol.for('kyvelix.internal')] && globalThis[Symbol.for('kyvelix.internal')].__kyvelix_font_list),
      doc_fonts: typeof document !== 'undefined' && document.fonts ? {size: document.fonts.size, tag: Object.prototype.toString.call(document.fonts), check: typeof document.fonts.check, ready: !!document.fonts.ready} : null,
    };
    if (typeof document !== 'undefined' && document.fonts && typeof document.fonts.check === 'function') {
      out.fonts.check_segoe = document.fonts.check('12px "Segoe UI"');
      out.fonts.check_none = document.fonts.check('12px "NoSuchFontXYZ"');
    }
  } catch(e) { out.fonts_err = String(e); }
  // --- audio / battery / media / webrtc / permissions ---
  try {
    const __ac = globalThis.AudioContext;
    const __bv = __ac ? __ac.prototype.baseLatency : null;
    const __ov = __ac ? __ac.prototype.outputLatency : null;
    out.audio = {
      ac_type: typeof globalThis.AudioContext,
      base_val: __bv,
      out_val: __ov,
      base_desc: __ac ? desc(__ac.prototype, 'baseLatency') : null,
      out_desc: __ac ? desc(__ac.prototype, 'outputLatency') : null,
      off_type: typeof globalThis.OfflineAudioContext,
      sr_desc: globalThis.OfflineAudioContext ? desc(OfflineAudioContext.prototype, 'startRendering') : null,
      sr_str: globalThis.OfflineAudioContext ? ser(OfflineAudioContext.prototype.startRendering) : null,
    };
  } catch(e) { out.audio_err = String(e); }
  try {
    out.webrtc = typeof globalThis.RTCPeerConnection === 'function' ? {
      co: ser(RTCPeerConnection.prototype.createOffer),
      ca: ser(RTCPeerConnection.prototype.createAnswer),
      co_desc: desc(RTCPeerConnection.prototype, 'createOffer'),
      ca_desc: desc(RTCPeerConnection.prototype, 'createAnswer'),
    } : ['absent'];
  } catch(e) { out.webrtc_err = String(e); }
  try {
    out.perf = {
      type: typeof globalThis.performance,
      now_str: typeof performance !== 'undefined' ? ser(performance.now) : null,
      mem: typeof performance !== 'undefined' && performance.memory ? {limit: performance.memory.jsHeapSizeLimit, total: performance.memory.totalJSHeapSize, used: performance.memory.usedJSHeapSize, frozen: Object.isFrozen(performance.memory)} : null,
      mem_desc: typeof performance !== 'undefined' ? desc(performance, 'memory') : null,
      gebt: typeof performance !== 'undefined' ? typeof performance.getEntriesByType : null,
      gebt_desc: typeof performance !== 'undefined' ? desc(performance, 'getEntriesByType') : null,
      entries: typeof performance !== 'undefined' && typeof performance.getEntriesByType === 'function' ? performance.getEntriesByType('navigation').map(e => ({name:e.name, entryType:e.entryType, nextHopProtocol:e.nextHopProtocol, responseStatus:e.responseStatus, toJSON: typeof e.toJSON})) : null,
      now_own: typeof performance !== 'undefined' ? Object.prototype.hasOwnProperty.call(performance, 'now') : null,
      now_vals: typeof performance !== 'undefined' ? [performance.now(), performance.now(), performance.now()].map(x => Math.round(x*10)/10 >= 0) : null,
    };
  } catch(e) { out.perf_err = String(e); }
  // --- visibility / proto / surface ---
  try {
    out.visibility = typeof document !== 'undefined' ? {hidden: document.hidden, state: document.visibilityState, tag: Object.prototype.toString.call(document)} : null;
    if (typeof Document !== 'undefined') out.visibility_proto = {hidden: desc(Document.prototype, 'hidden'), state: desc(Document.prototype, 'visibilityState')};
  } catch(e) { out.vis_err = String(e); }
  try {
    const op = Object.getOwnPropertyDescriptor(Object.prototype, '__proto__');
    out.proto = {hasGet: !!op.get, hasSet: !!op.set, getStr: ser(op.get), setStr: ser(op.set)};
  } catch(e) { out.proto_err = String(e); }
  try {
    out.surface = {
      json_raw: desc(JSON, 'rawJSON'), json_raw_str: ser(JSON.rawJSON), json_israw: ser(JSON.isRawJSON),
      gcs_exists: typeof globalThis.getComputedStyle,
      gcs_str: typeof globalThis.getComputedStyle === 'function' ? ser(globalThis.getComputedStyle) : null,
      fn_toString: ser(Function.prototype.toString),
      shim_shape: (function(){
        const fns = [];
        try { if (typeof navigator !== 'undefined' && navigator.javaEnabled) fns.push(['javaEnabled', navigator.javaEnabled]); } catch(e){}
        try { if (typeof navigator !== 'undefined' && navigator.sendBeacon) fns.push(['sendBeacon', navigator.sendBeacon]); } catch(e){}
        try { if (typeof HTMLCanvasElement !== 'undefined') fns.push(['toDataURL', HTMLCanvasElement.prototype.toDataURL]); } catch(e){}
        try { if (typeof WebGLRenderingContext !== 'undefined') fns.push(['getParameter', WebGLRenderingContext.prototype.getParameter]); } catch(e){}
        try { if (typeof Date !== 'undefined') fns.push(['getTimezoneOffset', Date.prototype.getTimezoneOffset]); } catch(e){}
        try { if (typeof Intl !== 'undefined') fns.push(['resolvedOptions', Intl.DateTimeFormat.prototype.resolvedOptions]); } catch(e){}
        const res = {};
        for (const [n, f] of fns) {
          let ext = 'no'; try { class X extends f {} ext = 'yes'; } catch(e) { ext = e.name; }
          res[n] = {name: f.name, len: f.length, hasProto: Object.prototype.hasOwnProperty.call(f,'prototype'), own: Object.getOwnPropertyNames(f).sort(), str: Function.prototype.toString.call(f), extends: ext,
            newThrows: (()=>{ try { new f(); return false; } catch(e) { return e.name; } })()};
        }
        return res;
      })(),
    };
  } catch(e) { out.surface_err = String(e && e.stack || e); }
  // --- cleanup cdc ---
  out.cdc = {cdc: 'cdc_x' in globalThis, webdriver: '__webdriver_x' in globalThis};
  globalThis.__w396_probe_out = out;
})();
