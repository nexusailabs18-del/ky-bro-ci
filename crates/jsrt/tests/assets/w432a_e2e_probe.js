// KYVELIX-W432A — end-to-end anti-detection probe for the REAL engine.
//
// Runs inside the page realm of a live kyvelix target (CDP Runtime.evaluate),
// once per (engine, mode, persona) cell. It reads only public browser APIs and
// returns plain JSON, so the same script runs unchanged on QuickJS and JSC.
//
// Output groups:
//   id.*   — persona identity surfaces: MUST be byte-identical between
//            extraction mode and full_compat (AGENTS hard constraint #3).
//   geo.*  — geometry/DOM surfaces: extraction uses the W409A/W415A stub
//            provider, full_compat runs real layout, so values may differ.
//   self.* — invariants that must hold INSIDE a mode (extraction bugs show
//            here; full_compat reports the real-layout truth).
//   async.* — observer/queue dependent surfaces (collected by
//            __ky432probeAsync).
//
// Order matters: geometry is sampled BEFORE any getComputedStyle call so the
// lazy-CSS visibility index (W423A) is exercised, then again AFTER escalation
// so the W416A "computed none but stub box > 0" risk is measured.

(function () {
    'use strict';

    var G = globalThis;
    function call(fn, dflt) { try { var v = fn(); return v === undefined ? dflt : v; } catch (e) { return 'ERR:' + String(e && e.message || e).slice(0, 120); } }
    function r3(v) { return (typeof v === 'number' && isFinite(v)) ? Math.round(v * 1000) / 1000 : v; }
    function fnv(s) {
        var h = 2166136261 >>> 0; s = String(s);
        for (var i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 16777619) >>> 0; }
        return h >>> 0;
    }
    function native(fn) { return call(function () { return Function.prototype.toString.call(fn); }, null); }
    function el(id) {
        return call(function () {
            if (id === 'html') return G.document.documentElement;
            if (id === 'body') return G.document.body;
            return G.document.getElementById(id);
        }, null);
    }
    function rect(elv) {
        return call(function () {
            var b = elv.getBoundingClientRect();
            return [r3(b.x), r3(b.y), r3(b.width), r3(b.height)];
        }, null);
    }

    var ELEMENT_IDS = [
        'html', 'body', 'visible-block', 'visible-inline', 'hidden-inline',
        'hidden-attr', 'hidden-parent', 'hidden-ancestor', 'vis-hidden',
        'class-hidden', 'class-hidden-child', 'honeypot', 'override',
        'lazy-hidden', 'img1'
    ];

    // ---- phase 1: identity surfaces ------------------------------------
    function identity() {
        var o = {};
        o.nav = call(function () {
            var n = G.navigator || {};
            return {
                userAgent: n.userAgent, appVersion: n.appVersion, appName: n.appName,
                appCodeName: n.appCodeName, product: n.product, productSub: n.productSub,
                vendor: n.vendor, vendorSub: n.vendorSub, platform: n.platform,
                language: n.language, languages: String(n.languages),
                hardwareConcurrency: n.hardwareConcurrency, deviceMemory: n.deviceMemory,
                maxTouchPoints: n.maxTouchPoints, webdriver: n.webdriver,
                cookieEnabled: n.cookieEnabled, onLine: n.onLine,
                doNotTrack: n.doNotTrack, pdfViewerEnabled: n.pdfViewerEnabled,
                plugLen: n.plugins && n.plugins.length, mimeLen: n.mimeTypes && n.mimeTypes.length,
                conn: n.connection ? [n.connection.effectiveType, n.connection.downlink, n.connection.rtt, n.connection.saveData] : null,
                uach: n.userAgentData ? [String(n.userAgentData.brands), n.userAgentData.platform, n.userAgentData.mobile] : null,
                chrome: G.chrome ? Object.keys(G.chrome).sort() : null,
                perms: n.permissions ? native(n.permissions.query) : null
            };
        }, null);
        o.screen = call(function () {
            var s = G.screen || {};
            return [s.width, s.height, s.availWidth, s.availHeight, s.colorDepth, s.pixelDepth,
                s.orientation ? [s.orientation.type, s.orientation.angle] : null];
        }, null);
        o.win = call(function () {
            return [G.innerWidth, G.innerHeight, G.outerWidth, G.outerHeight,
                G.devicePixelRatio, G.screenX, G.screenY, G.scrollX, G.scrollY];
        }, null);
        o.tz = call(function () {
            return [new Date(0).getTimezoneOffset(), new Date(1600000000000).toString().length,
                call(function () { return Intl.DateTimeFormat().resolvedOptions().timeZone; }, null),
                call(function () { return Intl.DateTimeFormat().resolvedOptions().locale; }, null),
                call(function () { return (1234.5).toLocaleString(); }, null),
                call(function () { return new Date(0).toLocaleString(); }, null)];
        }, null);
        o.natives = {
            matchMedia: call(function () { return native(G.matchMedia); }, null),
            perfNow: call(function () { return native(G.performance.now); }, null),
            gbcr: call(function () { return native(G.document.documentElement.getBoundingClientRect); }, null),
            getContext: call(function () { return native(HTMLCanvasElement.prototype.getContext); }, null),
            toDataURL: call(function () { return native(HTMLCanvasElement.prototype.toDataURL); }, null),
            getParameter: call(function () { return native(G.WebGLRenderingContext && G.WebGLRenderingContext.prototype.getParameter); }, null),
            fetch: call(function () { return native(G.fetch); }, null),
            xhrOpen: call(function () { return native(G.XMLHttpRequest && G.XMLHttpRequest.prototype.open); }, null),
            pushState: call(function () { return native(G.history && G.history.pushState); }, null),
            tzOffset: call(function () { return native(Date.prototype.getTimezoneOffset); }, null),
            intlResolved: call(function () { return native(Intl.DateTimeFormat.prototype.resolvedOptions); }, null),
            rtc: call(function () { return native(G.RTCPeerConnection); }, null),
            acStart: call(function () { return native(G.OfflineAudioContext && G.OfflineAudioContext.prototype.startRendering); }, null),
            addListener: call(function () { return native(G.EventTarget && G.EventTarget.prototype.addEventListener); }, null)
        };
        o.shape = call(function () {
            function n(ctor) { return ctor ? Object.getOwnPropertyNames(ctor.prototype).length : null; }
            return [n(G.CanvasRenderingContext2D), n(G.WebGLRenderingContext), n(G.WebGL2RenderingContext),
                n(G.AudioContext), n(G.OfflineAudioContext), n(G.RTCPeerConnection),
                n(G.CanvasRenderingContext2D) && call(function () { return String(G.CanvasRenderingContext2D.prototype.getContext); }, '') && false];
        }, null);
        o.canvas = call(function () {
            var c = G.document.createElement('canvas');
            c.width = 220; c.height = 60;
            var x = c.getContext('2d');
            x.textBaseline = 'top'; x.font = '14px Arial';
            x.fillStyle = '#f60'; x.fillRect(10, 10, 100, 30);
            x.fillStyle = '#069'; x.fillText('Kyvelix 432a', 12, 15);
            x.fillStyle = 'rgba(102,204,0,0.7)'; x.fillText('Kyvelix 432a', 14, 17);
            var d = x.getImageData(0, 0, 220, 60).data;
            var acc = 0;
            for (var i = 0; i < d.length; i += 97) acc = (acc + d[i] * (i + 1)) % 1000000007;
            return [c.toDataURL().length, fnv(c.toDataURL()), acc, d.length];
        }, null);
        o.webgl = call(function () {
            var c = G.document.createElement('canvas');
            var gl = c.getContext('webgl');
            if (!gl) return null;
            var dbg = gl.getExtension('WEBGL_debug_renderer_info');
            return [gl.getParameter(gl.VENDOR), gl.getParameter(gl.RENDERER),
                gl.getParameter(gl.VERSION), gl.getParameter(gl.SHADING_LANGUAGE_VERSION),
                gl.getParameter(gl.MAX_TEXTURE_SIZE), gl.getSupportedExtensions().length,
                dbg ? gl.getParameter(dbg.UNMASKED_VENDOR_WEBGL) : null,
                dbg ? gl.getParameter(dbg.UNMASKED_RENDERER_WEBGL) : null];
        }, null);
        o.fonts = call(function () {
            var f = G.document.fonts;
            if (!f) return null;
            return [f.size, f.status, f.check('14px Arial'), f.check('14px NoSuchFontFamily432a')];
        }, null);
        o.globals = call(function () {
            return ['__kyExtractMode', '__kyScrapeGeometry', '__kyScrapeLazyCss', '__kyScrapeInlineVis',
                '__kyScrapePersonaViewport', '__kyvelix_fp_units']
                .map(function (k) { return [k, typeof G[k], G[k] === undefined ? null : String(G[k])]; });
        }, null);
        o.types = call(function () {
            var names = ['Element', 'HTMLCanvasElement', 'WebGLRenderingContext', 'AudioContext',
                'OfflineAudioContext', 'RTCPeerConnection', 'matchMedia', 'performance',
                'ResizeObserver', 'IntersectionObserver', 'MutationObserver'];
            return names.map(function (n) { return [n, typeof G[n]]; });
        }, null);
        return o;
    }

    // ---- phase 2: DOM / geometry surfaces ------------------------------
    function geometry() {
        var o = { elements: {}, order: ELEMENT_IDS };
        for (var i = 0; i < ELEMENT_IDS.length; i++) {
            var id = ELEMENT_IDS[i], e = el(id);
            if (!e) { o.elements[id] = null; continue; }
            o.elements[id] = {
                ow: call(function () { return e.offsetWidth; }, null),
                oh: call(function () { return e.offsetHeight; }, null),
                ol: call(function () { return e.offsetLeft; }, null),
                ot: call(function () { return e.offsetTop; }, null),
                cw: call(function () { return e.clientWidth; }, null),
                ch: call(function () { return e.clientHeight; }, null),
                sw: call(function () { return e.scrollWidth; }, null),
                sh: call(function () { return e.scrollHeight; }, null),
                op: call(function () { return e.offsetParent ? (e.offsetParent.id || e.offsetParent.localName) : null; }, null),
                bcr: rect(e),
                ncr: call(function () { return e.getClientRects().length; }, null),
                n: call(function () { return e.textContent; }, null),
                it: call(function () { return e.innerText; }, null)
            };
        }
        o.doc = {
            htmlCW: call(function () { return G.document.documentElement.clientWidth; }, null),
            htmlCH: call(function () { return G.document.documentElement.clientHeight; }, null),
            bodyCW: call(function () { return G.document.body.clientWidth; }, null),
            bodyCH: call(function () { return G.document.body.clientHeight; }, null),
            htmlBCR: rect(G.document.documentElement),
            bodyBCR: rect(G.document.body),
            readyState: call(function () { return G.document.readyState; }, null),
            compatMode: call(function () { return G.document.compatMode; }, null),
            elementFromPoint: call(function () {
                var b = G.document.getElementById('visible-block').getBoundingClientRect();
                var hit = G.document.elementFromPoint(b.x + b.width / 2, b.y + b.height / 2);
                return hit ? (hit.id || hit.localName) : null;
            }, null),
            elementFromPoint00: call(function () {
                var hit = G.document.elementFromPoint(0, 0);
                return hit ? (hit.id || hit.localName) : null;
            }, null)
        };
        o.media = call(function () {
            function m(q) { return G.matchMedia(q).matches; }
            return {
                minInner: m('(min-width:' + G.innerWidth + 'px)'),
                maxInner: m('(max-width:' + G.innerWidth + 'px)'),
                minInnerH: m('(min-height:' + G.innerHeight + 'px)'),
                orientationPortrait: m('(orientation: portrait)'),
                orientationLandscape: m('(orientation: landscape)'),
                devWidth: m('(device-width:' + G.screen.width + 'px)'),
                devHeight: m('(device-height:' + G.screen.height + 'px)'),
                resolution: m('(resolution:' + G.devicePixelRatio + 'dppx)'),
                minResolution: m('(min-resolution:' + G.devicePixelRatio + 'dppx)'),
                dark: m('(prefers-color-scheme: dark)'),
                light: m('(prefers-color-scheme: light)'),
                pointerFine: m('(pointer: fine)'),
                hoverHover: m('(hover: hover)'),
                mm_ml: call(function () { return native(G.matchMedia('(min-width:1px)').addListener); }, null)
            };
        }, null);
        o.scroll = call(function () {
            try { G.scrollTo(0, 120); } catch (_) {}
            return [G.scrollY, G.scrollX, G.pageYOffset];
        }, null);
        return o;
    }

    // ---- phase 3: computed style after lazy-CSS escalation ------------
    function computed() {
        var o = {};
        for (var i = 0; i < ELEMENT_IDS.length; i++) {
            var id = ELEMENT_IDS[i], e = el(id);
            if (!e) { o[id] = null; continue; }
            o[id] = call(function () {
                var cs = G.getComputedStyle(e);
                return [cs.display, cs.visibility, cs.position, cs.width, cs.height, cs.color, cs.fontSize];
            }, null);
        }
        o.docStyle = call(function () {
            var cs = G.getComputedStyle(G.document.documentElement);
            return [cs.display, cs.visibility, cs.width, cs.height];
        }, null);
        return o;
    }

    // ---- phase 4: geometry re-read after escalation -------------------
    function geometry2() {
        var o = {};
        var ids = ['visible-block', 'class-hidden', 'class-hidden-child', 'vis-hidden', 'honeypot', 'hidden-inline'];
        for (var i = 0; i < ids.length; i++) {
            var id = ids[i], e = el(id);
            if (!e) { o[id] = null; continue; }
            o[id] = {
                ow: call(function () { return e.offsetWidth; }, null),
                oh: call(function () { return e.offsetHeight; }, null),
                bcr: rect(e),
                op: call(function () { return e.offsetParent ? (e.offsetParent.id || e.offsetParent.localName) : null; }, null)
            };
        }
        return o;
    }

    // ---- invariants that must hold INSIDE a mode ----------------------
    function checks(idBlock, geoBlocks, early, late) {
        var c = Object.create(null);
        function check(name, ok, detail) { c[name] = { ok: !!ok, detail: detail }; }
        var g1 = geoBlocks.geo, g2 = geoBlocks.geo2, cp = geoBlocks.computed;
        var missing = [];
        for (var mi = 0; mi < g1.order.length; mi++) {
            if (!g1.elements[g1.order[mi]]) missing.push(g1.order[mi]);
        }
        check('all_fixture_elements_present', missing.length === 0, missing.join(','));
        if (missing.length) return c;
        var vw = idBlock.win[0], vh = idBlock.win[1];
        var sw = idBlock.screen[0], sh = idBlock.screen[1];
        var ow = idBlock.win[2], oh = idBlock.win[3], dpr = idBlock.win[4];
        var html = g1.elements.html, body = g1.elements.body;
        var vb = g1.elements['visible-block'], vih = g1.elements['hidden-inline'];
        var vh_el = g1.elements['vis-hidden'], ch = g1.elements['class-hidden'];
        var chc = g1.elements['class-hidden-child'], hp = g1.elements.honeypot;
        var ov = g1.elements.override;

        check('vw_positive', vw > 0 && vh > 0, vw + 'x' + vh);
        check('html_client_matches_inner', html.cw === vw && html.ch === vh, html.cw + 'x' + html.ch + ' vs ' + vw + 'x' + vh);
        check('html_offset_matches_client', html.ow === html.cw || html.ow === 0, html.ow + '/' + html.cw);
        check('html_bcr_width_vw', Math.abs(html.bcr[2] - vw) < 1.5, html.bcr[2] + ' vs ' + vw);
        check('body_bcr_nonzero', body.bcr[2] > 0 && body.bcr[3] > 0, String(body.bcr));
        check('visible_block_nonzero', vb.ow > 0 && vb.oh > 0 && vb.bcr[2] > 0, vb.ow + 'x' + vb.oh + ' bcr ' + vb.bcr);
        var opEl = vb.op ? el(vb.op) : null;
        var opb = opEl ? rect(opEl) : [0, 0, 0, 0];
        check('gBCR_offset_agree_visible', Math.abs(vb.bcr[0] - (vb.ol + opb[0])) < 1.5 && Math.abs(vb.bcr[1] - (vb.ot + opb[1])) < 1.5, vb.bcr + ' vs ' + [vb.ol, vb.ot] + ' op ' + vb.op + ' ' + opb);
        check('gBCR_size_agree_offset', Math.abs(vb.bcr[2] - vb.ow) < 1.5 && Math.abs(vb.bcr[3] - vb.oh) < 1.5, vb.bcr + ' vs ' + [vb.ow, vb.oh]);
        check('visible_has_offsetParent', vb.op !== null, String(vb.op));
        check('visible_inside_viewport', vb.bcr[0] >= 0 && vb.bcr[1] >= 0 && vb.bcr[0] + vb.bcr[2] <= vw + 1, String(vb.bcr) + ' vw ' + vw);
        check('inline_display_none_zero_box', vih.ow === 0 && vih.oh === 0 && vih.bcr[2] === 0 && vih.bcr[3] === 0, vih.ow + 'x' + vih.oh + ' bcr ' + vih.bcr);
        check('inline_display_none_null_offsetParent', vih.op === null, String(vih.op));
        check('inline_display_none_computed', cp['hidden-inline'] && cp['hidden-inline'][0] === 'none', String(cp['hidden-inline']));
        check('vis_hidden_keeps_box', vh_el.ow > 0 && vh_el.bcr[2] > 0 && cp['vis-hidden'] && cp['vis-hidden'][1] === 'hidden', vh_el.ow + ' / ' + String(cp['vis-hidden']));
        check('class_hidden_zero_box', ch.ow === 0 && ch.bcr[2] === 0, ch.ow + ' bcr ' + ch.bcr);
        check('class_hidden_computed_none', cp['class-hidden'] && cp['class-hidden'][0] === 'none', String(cp['class-hidden']));
        check('class_hidden_child_zero', chc.ow === 0 && chc.bcr[2] === 0, chc.ow + ' bcr ' + chc.bcr);
        check('class_hidden_child_computed_none', cp['class-hidden-child'] && cp['class-hidden-child'][0] === 'none', String(cp['class-hidden-child']));
        check('honeypot_offscreen', hp.bcr[0] < 0 || hp.bcr[1] < 0, String(hp.bcr));
        check('override_visible', ov.ow > 0 && ov.bcr[2] > 0 && cp['override'] && cp['override'][0] !== 'none', ov.ow + ' / ' + String(cp['override']));
        // phase1 vs phase3: materializing CSS must not change stub/real boxes
        var post = geoBlocks.geo2;
        var keys = ['visible-block', 'vis-hidden', 'honeypot', 'hidden-inline'];
        for (var i = 0; i < keys.length; i++) {
            var k = keys[i], a = g1.elements[k], b = post[k];
            check('stable_after_css_' + k, a && b && a.ow === b.ow && a.oh === b.oh && String(a.bcr) === String(b.bcr), (a && a.ow) + '->' + (b && b.ow));
        }
        check('stable_after_css_class_hidden', ch.ow === post['class-hidden'].ow, ch.ow + '->' + post['class-hidden'].ow);
        // matchMedia vs window/screen/DPR
        var m = g1.media;
        check('matchMedia_min_width', m.minInner === true, String(m.minInner));
        check('matchMedia_max_width', m.maxInner === true, String(m.maxInner));
        check('matchMedia_min_height', m.minInnerH === true, String(m.minInnerH));
        check('matchMedia_orientation', m.orientationPortrait === (vh > vw) && m.orientationLandscape === (vw >= vh), m.orientationPortrait + '/' + m.orientationLandscape + ' vw/vh ' + vw + '/' + vh);
        check('matchMedia_device_width', m.devWidth === true, String(m.devWidth));
        check('matchMedia_device_height', m.devHeight === true, String(m.devHeight));
        check('matchMedia_resolution', m.resolution === true && m.minResolution === true, m.resolution + '/' + m.minResolution + ' dpr ' + dpr);
        check('matchMedia_scheme_exclusive', m.dark !== m.light, m.dark + '/' + m.light);
        // window vs screen
        check('outer_le_screen_w', ow <= sw, ow + ' vs ' + sw);
        check('outer_le_screen_h', oh <= sh, oh + ' vs ' + sh);
        check('inner_le_outer', vw <= ow && vh <= oh, vw + 'x' + vh + ' vs ' + ow + 'x' + oh);
        check('dpr_plausible', dpr >= 1 && dpr <= 3, String(dpr));
        // elementFromPoint
        check('efp_center_hits_visible', g1.doc.elementFromPoint === 'visible-block' || g1.doc.elementFromPoint === 'visible-block-text', String(g1.doc.elementFromPoint));
        check('efp_00_not_honeypot', g1.doc.elementFromPoint00 !== 'honeypot', String(g1.doc.elementFromPoint00));
        check('innerText_excludes_hidden', String(body.it || '').indexOf('CLASS_TOKEN') < 0 && String(body.it || '').indexOf('INLINE_TOKEN') < 0, String(body.it || '').slice(0, 200));
        check('innerText_has_visible', String(body.it || '').indexOf('VISIBLE_TOKEN') >= 0, String(body.it || '').slice(0, 200));
        // identity self-consistency
        check('ua_has_platform_token', /Windows|Macintosh|Linux|Android/.test(String(idBlock.nav.userAgent)), String(idBlock.nav.userAgent).slice(0, 90));
        check('platform_vs_ua', (String(idBlock.nav.platform).indexOf('Win') >= 0 && /Windows/.test(idBlock.nav.userAgent)) ||
            (String(idBlock.nav.platform).indexOf('Mac') >= 0 && /Macintosh/.test(idBlock.nav.userAgent)) ||
            (String(idBlock.nav.platform).indexOf('Android') >= 0 && /Android/.test(idBlock.nav.userAgent)) ||
            (String(idBlock.nav.platform).indexOf('Linux') >= 0 && /Linux/.test(idBlock.nav.userAgent)),
            String(idBlock.nav.platform));
        check('native_toString_shape', String(idBlock.natives.gbcr).indexOf('[native code]') >= 0, String(idBlock.natives.gbcr));
        // W442A F1/F2: extraction resource gate (img placeholder, lazy stylesheet)
        var isExt = !!(early && early.extract === true);
        check('f1_img_placeholder', !isExt || (early.imgComplete === true && early.imgNW === 0 && early.imgNH === 0), JSON.stringify(early));
        check('f2_lazy_css_deferred_at_parse', !isExt || (early.rules && early.rules.length > 1 && early.rules[1] === 0), JSON.stringify(early));
        check('f2_lazy_css_hidden_after_escalation', !!(late && late.lazyOW === 0 && late.lazyOH === 0 && late.lazyBCR && late.lazyBCR[2] === 0 && cp['lazy-hidden'] && cp['lazy-hidden'][0] === 'none'), JSON.stringify(late) + ' cp=' + String(cp['lazy-hidden']));
        return c;
    }

    G.__ky432probe = function () {
        var cap = { replies: [], wrapped: false, sheets: [], nodes: null };
        var I = call(function () { return G[Symbol.for('kyvelix.internal')]; }, null);
        var host = I && I.__kyvelix_offset_geom;
        if (typeof host === 'function') {
            cap.wrapped = true;
            I.__kyvelix_offset_geom = function (payload) {
                var rep = host(payload);
                try {
                    var pl = JSON.parse(payload);
                    var tn = pl.nodes && pl.nodes[pl.target];
                    cap.replies.push({
                        id: tn && (tn.id || tn.i || (tn.a && (tn.a.id || tn.a[2])) || null),
                        node: tn ? JSON.stringify(tn).slice(0, 120) : null,
                        op: rep && rep.op, l: rep && rep.l, t: rep && rep.t, w: rep && rep.w, h: rep && rep.h,
                        rx: rep && rep.rx, ry: rep && rep.ry, rw: rep && rep.rw, rh: rep && rep.rh,
                        n: pl.nodes && pl.nodes.length, sh: (pl.sheets || []).length
                    });
                    if (!cap.nodes) cap.nodes = pl.nodes && pl.nodes.length;
                    if (cap.sheets.length < 3) cap.sheets.push((pl.sheets || []).join('|').slice(0, 160));
                } catch (_) {}
                return rep;
            };
        }
        var early = call(function () {
            var img = G.document.getElementById('img1');
            var I = G[Symbol.for('kyvelix.internal')];
            var sh = G.document.styleSheets || [];
            var rules = [];
            for (var si = 0; si < sh.length; si++) {
                try { rules.push(sh[si].cssRules ? sh[si].cssRules.length : -1); } catch (e) { rules.push('ERR'); }
            }
            return {
                imgComplete: img ? img.complete : null,
                imgNW: img ? img.naturalWidth : null,
                imgNH: img ? img.naturalHeight : null,
                sheets: sh.length,
                rules: rules,
                extract: !!(I && I.__kyScrapeGeometry === true),
                scrapeLazy: !!(I && I.__kyScrapeLazyCss === true),
                internalKeys: I ? Object.keys(I).slice(0, 40) : null
            };
        }, null);
        var idBlock = identity();
        var geo = geometry();
        var computedBlock = computed();
        var geo2 = geometry2();
        var late = call(function () {
            var img = G.document.getElementById('img1');
            var lh = G.document.getElementById('lazy-hidden');
            var sh = G.document.styleSheets || [];
            var rules = [];
            for (var si = 0; si < sh.length; si++) {
                try { rules.push(sh[si].cssRules ? sh[si].cssRules.length : -1); } catch (e) { rules.push('ERR'); }
            }
            return {
                imgComplete: img ? img.complete : null,
                imgNW: img ? img.naturalWidth : null,
                imgNH: img ? img.naturalHeight : null,
                sheets: sh.length,
                rules: rules,
                lazyOW: lh ? lh.offsetWidth : null,
                lazyOH: lh ? lh.offsetHeight : null,
                lazyBCR: lh ? rect(lh) : null
            };
        }, null);
        if (cap.wrapped) { try { I.__kyvelix_offset_geom = host; } catch (_) {} }
        var blocks = { geo: geo, computed: computedBlock, geo2: geo2 };
        return { id: idBlock, geo: geo, computed: computedBlock, geo2: geo2, dbg: cap, early: early, late: late, self: checks(idBlock, blocks, early, late) };
    };

    // ---- async observers ----------------------------------------------
    G.__ky432probeAsync = function () {
        return new Promise(function (resolve) {
            var out = { ro: null, io: null, perf: null, scroll: null };
            function finish() { resolve(out); }
            try {
                var vb = G.document.getElementById('visible-block');
                if (G.ResizeObserver) {
                    var ro = new G.ResizeObserver(function (entries) {
                        out.ro = entries.map(function (e) {
                            var b = e.contentRect || {};
                            return [r3(b.width), r3(b.height), e.target && e.target.id];
                        });
                    });
                    ro.observe(vb);
                }
                if (G.IntersectionObserver) {
                    var io = new G.IntersectionObserver(function (entries) {
                        out.io = entries.map(function (e) {
                            var b = e.boundingClientRect || {};
                            return [e.isIntersecting, r3(e.intersectionRatio), r3(b.width), r3(b.height), e.target && e.target.id];
                        });
                    });
                    io.observe(vb);
                }
            } catch (e) { out.err = String(e && e.message || e).slice(0, 120); }
            setTimeout(function () {
                out.perf = call(function () {
                    return G.performance.getEntriesByType('navigation').map(function (n) {
                        return [n.entryType, typeof n.startTime, typeof n.duration, n.name === undefined ? null : typeof n.name];
                    });
                }, null);
                finish();
            }, 60);
        });
    };
})();