// KYVELIX-W413A — scrape-mode surface self-consistency probe corpus.
//
// Loaded AFTER the mock DOM surface + fingerprint prelude are installed.
// The surface setup (below) mirrors what the cdp prelude + W409A layout stub
// expose in scrape mode; the probe only reads public browser APIs, so the same
// script runs unchanged on QuickJS and JavaScriptCore.
//
// Exports:
//   __kyScrapeSetup(spec)  — install the scrape-mode DOM/window surface
//   __kyScrapeProbe()      — return [{surface, expected, actual, ok}, ...]

(function () {
    'use strict';

    function __kyScrapeSetup(spec) {
        var G = globalThis;
        var I = G[Symbol.for('kyvelix.internal')] || (G[Symbol.for('kyvelix.internal')] = Object.create(null));

        // ---- cdp-prelude viewport constants (W409A / M6-FP) -----------------
        // cdp's DOM prelude initializes its own viewport to 1024x768 and
        // exposes __kyvelix_set_viewport(w,h) to the prelude layer. We mirror
        // those defaults; the fingerprint prelude is expected to drive them
        // from the persona.
        var cdpVW = 1024, cdpVH = 768;
        I.__kyvelix_set_viewport = function (w, h) {
            if (typeof w === 'number' && w > 0 && isFinite(w)) cdpVW = Math.floor(w);
            if (typeof h === 'number' && h > 0 && isFinite(h)) cdpVH = Math.floor(h);
            return { width: cdpVW, height: cdpVH };
        };
        I.__ky_cdp_viewport = function () { return { width: cdpVW, height: cdpVH }; };

        // ---- window / minimal globals --------------------------------------
        if (typeof G.window === 'undefined') G.window = G;
        if (typeof G.navigator === 'undefined') G.navigator = {};
        if (typeof G.location === 'undefined') G.location = { href: 'about:blank' };
        if (typeof G.console === 'undefined') {
            var noop = function () {};
            G.console = { log: noop, warn: noop, error: noop, info: noop, debug: noop, trace: noop };
        }
        if (typeof G.setTimeout === 'undefined') G.setTimeout = function () { return 1; };
        if (typeof G.clearTimeout === 'undefined') G.clearTimeout = function () {};
        if (typeof G.queueMicrotask === 'undefined') G.queueMicrotask = function (cb) { Promise.resolve().then(cb); };

        // screen starts as an empty host object (headless): fp prelude fills it.
        if (typeof G.screen === 'undefined') G.screen = {};

        // ---- elements from the W409A layout stub snapshot -------------------
        var byId = Object.create(null);
        var elements = [];
        for (var i = 0; i < spec.elements.length; i++) {
            var s = spec.elements[i];
            var el = {
                nodeType: 1,
                localName: s.tag,
                tagName: String(s.tag).toUpperCase(),
                id: s.id,
                _spec: s,
                _parent: null,
                _attrs: s.style ? { style: s.style, 'class': s.className || '' } : { 'class': s.className || '' },
                parentNode: null,
                ownerDocument: null,
                getAttribute: function (name) {
                    var k = String(name).toLowerCase();
                    if (k === 'style') return this._spec.style || null;
                    if (k === 'hidden' && this._spec.hiddenAttr) return '';
                    if (k === 'class') return this._spec.className || null;
                    return null;
                },
                getBoundingClientRect: function () {
                    var r = this._spec.rect;
                    return { x: r.x, y: r.y, left: r.x, top: r.y, right: r.x + r.width, bottom: r.y + r.height, width: r.width, height: r.height };
                },
                getClientRects: function () { return [this.getBoundingClientRect()]; },
                contains: function (other) {
                    var n = other;
                    while (n) { if (n === this) return true; n = n.parentNode; }
                    return false;
                },
            };
            Object.defineProperty(el, 'offsetWidth', { get: function () { return this._spec.offset.w; }, configurable: true });
            Object.defineProperty(el, 'offsetHeight', { get: function () { return this._spec.offset.h; }, configurable: true });
            Object.defineProperty(el, 'offsetLeft', { get: function () { return this._spec.offset.l; }, configurable: true });
            Object.defineProperty(el, 'offsetTop', { get: function () { return this._spec.offset.t; }, configurable: true });
            Object.defineProperty(el, 'offsetParent', {
                get: function () {
                    if (this._spec.id === 'html' || this._spec.id === 'body') return null;
                    if (this._spec.offsetParent == null) return null;
                    return byId[this._spec.offsetParent] || null;
                },
                configurable: true
            });
            Object.defineProperty(el, 'clientWidth', {
                get: function () {
                    if (this._spec.id === 'html') return cdpVW;
                    return this._spec.client.w;
                },
                configurable: true
            });
            Object.defineProperty(el, 'clientHeight', {
                get: function () {
                    if (this._spec.id === 'html') return cdpVH;
                    return this._spec.client.h;
                },
                configurable: true
            });
            Object.defineProperty(el, 'scrollWidth', { get: function () { return this._spec.scroll.w; }, configurable: true });
            Object.defineProperty(el, 'scrollHeight', { get: function () { return this._spec.scroll.h; }, configurable: true });
            byId[s.id] = el;
            elements.push(el);
        }
        for (var j = 0; j < spec.elements.length; j++) {
            var sj = spec.elements[j];
            var ej = byId[sj.id];
            ej.parentNode = sj.parent == null ? null : (byId[sj.parent] || null);
            ej._parent = ej.parentNode;
        }

        var html = byId.html;
        var body = byId.body;
        var doc = {
            nodeType: 9,
            documentElement: html,
            body: body,
            _probeElements: elements,
            defaultView: G,
            getElementById: function (id) { return byId[id] || null; },
            querySelector: function (sel) {
                if (sel && sel.charAt(0) === '#') return byId[sel.slice(1)] || null;
                return null;
            },
            querySelectorAll: function () { return []; },
            addEventListener: function () {},
            removeEventListener: function () {},
        };
        for (var k = 0; k < elements.length; k++) elements[k].ownerDocument = doc;
        G.document = doc;

        // ---- inline visibility (mirrors DOM inline style; no stylesheet) ----
        function parseInline(el) {
            var out = { display: '', visibility: '' };
            var style = (el._spec && el._spec.style) || '';
            var parts = style.split(';');
            for (var p = 0; p < parts.length; p++) {
                var ci = parts[p].indexOf(':');
                if (ci < 0) continue;
                var name = parts[p].slice(0, ci).trim().toLowerCase();
                var val = parts[p].slice(ci + 1).split('!important')[0].trim().toLowerCase();
                if (name === 'display') out.display = val;
                if (name === 'visibility') out.visibility = val;
            }
            if (el._spec && el._spec.hiddenAttr) out.display = 'none';
            if (el._spec && el._spec.inputHidden) out.display = 'none';
            // ancestor display:none / visibility inheritance
            var n = el.parentNode;
            while (n) {
                var p = parseInlineOwn(n);
                if (p.display === 'none') { out.display = 'none'; break; }
                if (!out.visibility && p.visibility) out.visibility = p.visibility;
                n = n.parentNode;
            }
            if (!out.display) {
                if (el._spec && el._spec.display) out.display = el._spec.display;
                else out.display = 'block';
            }
            if (!out.visibility) out.visibility = 'visible';
            return out;
        }
        function parseInlineOwn(el) {
            var out = { display: '', visibility: '' };
            var style = (el._spec && el._spec.style) || '';
            var parts = style.split(';');
            for (var p = 0; p < parts.length; p++) {
                var ci = parts[p].indexOf(':');
                if (ci < 0) continue;
                var name = parts[p].slice(0, ci).trim().toLowerCase();
                var val = parts[p].slice(ci + 1).split('!important')[0].trim().toLowerCase();
                if (name === 'display') out.display = val;
                if (name === 'visibility') out.visibility = val;
            }
            if (el._spec && el._spec.hiddenAttr) out.display = 'none';
            if (el._spec && el._spec.inputHidden) out.display = 'none';
            return out;
        }
        G.getComputedStyle = function (el) {
            var s = parseInline(el);
            return {
                display: s.display,
                visibility: s.visibility,
                getPropertyValue: function (prop) {
                    var p = String(prop).toLowerCase();
                    if (p === 'display') return s.display;
                    if (p === 'visibility') return s.visibility;
                    return '';
                },
                _probeComputed: true,
            };
        };

        // ---- engine-style matchMedia (viewport family via cdp viewport) -----
        // Mirrors cdp prelude's __kyCssMediaEval: viewport features use its
        // own __KY_VIEWPORT_W/H (cdpVW/cdpVH), which only tracks the persona
        // if the prelude syncs it. Device family is owned by fp prelude.
        G.matchMedia = function (query) {
            var q = String(query == null ? '' : query);
            var matches = false;
            var m = /^\(\s*(min-|max-)?\s*(width|height|orientation)\s*(?::\s*([^)]+?)\s*)?\)$/.exec(q.trim());
            if (m) {
                var prefix = m[1] || '', feature = m[2], raw = (m[3] || '').trim();
                if (feature === 'orientation') {
                    var orient = cdpVW >= cdpVH ? 'landscape' : 'portrait';
                    matches = raw.toLowerCase() === orient;
                } else {
                    var actual = feature === 'width' ? cdpVW : cdpVH;
                    var mm = /^([\d.]+)px$/.exec(raw);
                    if (mm) {
                        var val = parseFloat(mm[1]);
                        if (prefix === 'min-') matches = actual >= val;
                        else if (prefix === 'max-') matches = actual <= val;
                        else matches = actual === val;
                    }
                }
            }
            return {
                media: q, matches: matches, onchange: null,
                addListener: function () {}, removeListener: function () {},
                addEventListener: function () {}, removeEventListener: function () {},
                dispatchEvent: function () { return false; }
            };
        };

        // ---- elementFromPoint: hit-test stub rects --------------------------
        doc.elementFromPoint = function (x, y) {
            if (x < 0 || y < 0 || x >= cdpVW || y >= cdpVH) return null;
            for (var i = elements.length - 1; i >= 0; i--) {
                var el = elements[i];
                if (el.id === 'html' || el.id === 'body') continue;
                var s = el._spec;
                if (s.hidden || s.hiddenByAncestor) continue;
                var r = s.rect;
                if (r.width > 0 && r.height > 0 && x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height) return el;
            }
            return html;
        };

        // ---- ResizeObserver / IntersectionObserver entry derivation ---------
        // Mirrors the cdp prelude's entry shape, derived from the stub rect.
        G.ResizeObserver = function (cb) {
            this._cb = cb;
            this._targets = [];
        };
        G.ResizeObserver.prototype.observe = function (el) {
            if (!el || this._targets.indexOf(el) >= 0) return;
            this._targets.push(el);
            var r = el.getBoundingClientRect();
            var entry = {
                target: el,
                contentRect: { x: r.x, y: r.y, top: r.y, left: r.x, right: r.x + r.width, bottom: r.y + r.height, width: r.width, height: r.height },
                borderBoxSize: [{ inlineSize: r.width, blockSize: r.height }],
                contentBoxSize: [{ inlineSize: r.width, blockSize: r.height }],
            };
            if (typeof this._cb === 'function') this._cb([entry], this);
        };
        G.ResizeObserver.prototype.unobserve = function () {};
        G.ResizeObserver.prototype.disconnect = function () {};
        G.IntersectionObserver = function (cb) {
            this._cb = cb;
            this._targets = [];
        };
        G.IntersectionObserver.prototype.observe = function (el) {
            if (!el || this._targets.indexOf(el) >= 0) return;
            this._targets.push(el);
            var r = el.getBoundingClientRect();
            var visible = !(el._spec.hidden || el._spec.hiddenByAncestor);
            var intersects = visible && r.width > 0 && r.height > 0 && r.right > 0 && r.bottom > 0 && r.left < cdpVW && r.top < cdpVH;
            var entry = {
                target: el,
                isIntersecting: intersects,
                intersectionRatio: intersects ? 1 : 0,
                boundingClientRect: { x: r.x, y: r.y, top: r.y, left: r.x, right: r.x + r.width, bottom: r.y + r.height, width: r.width, height: r.height },
                rootBounds: { x: 0, y: 0, top: 0, left: 0, right: cdpVW, bottom: cdpVH, width: cdpVW, height: cdpVH },
                intersectionRect: intersects ? { x: r.x, y: r.y, top: r.y, left: r.x, right: r.x + r.width, bottom: r.y + r.height, width: r.width, height: r.height } : { x: 0, y: 0, top: 0, left: 0, right: 0, bottom: 0, width: 0, height: 0 },
                time: 0,
            };
            if (typeof this._cb === 'function') this._cb([entry], this);
        };
        G.IntersectionObserver.prototype.unobserve = function () {};
        G.IntersectionObserver.prototype.disconnect = function () {};

        // ---- scroll surface --------------------------------------------------
        G.scrollX = 0;
        G.scrollY = 0;
        G.pageXOffset = 0;
        G.pageYOffset = 0;
        G.scrollTo = function (x, y) {
            if (x && typeof x === 'object') { y = x.top; x = x.left; }
            if (typeof x === 'number' && isFinite(x)) G.scrollX = G.pageXOffset = x;
            if (typeof y === 'number' && isFinite(y)) G.scrollY = G.pageYOffset = y;
        };
        G.scrollBy = function (x, y) {
            if (x && typeof x === 'object') { y = x.top; x = x.left; }
            G.scrollTo(G.scrollX + (x || 0), G.scrollY + (y || 0));
        };

        return true;
    }

    function __kyScrapeProbe() {
        var out = [];
        function chk(surface, expected, actual, ok) {
            out.push({ surface: surface, expected: String(expected), actual: String(actual), ok: !!ok });
        }
        function num(v) { return typeof v === 'number' && isFinite(v); }
        function near(a, b) { return Math.abs(a - b) < 0.001; }

        var win = globalThis;
        var doc = globalThis.document;
        var de = doc.documentElement;
        var elements = doc._probeElements || [];

        // ---- window / screen / DPR ------------------------------------------
        // Capture the DOM viewport BEFORE any geometry read (in a real browser
        // documentElement.clientWidth is available before window.innerWidth is
        // touched; the prelude must already have sync'd it).
        var preTouchDW = de.clientWidth, preTouchDH = de.clientHeight;
        var iw = win.innerWidth, ih = win.innerHeight;
        var ow = win.outerWidth, oh = win.outerHeight;
        var dpr = win.devicePixelRatio;
        chk('window.innerWidth>0', '>0', iw, num(iw) && iw > 0);
        chk('window.innerHeight>0', '>0', ih, num(ih) && ih > 0);
        chk('screen.width>0', '>0', screen.width, num(screen.width) && screen.width > 0);
        chk('screen.height>0', '>0', screen.height, num(screen.height) && screen.height > 0);
        chk('screen.availWidth<=screen.width', '<= ' + screen.width, screen.availWidth,
            num(screen.availWidth) && screen.availWidth <= screen.width);
        chk('screen.availHeight<=screen.height', '<= ' + screen.height, screen.availHeight,
            num(screen.availHeight) && screen.availHeight <= screen.height);
        chk('innerWidth<=screen.availWidth', '<= ' + screen.availWidth, iw, iw <= screen.availWidth);
        chk('innerHeight<=screen.availHeight', '<= ' + screen.availHeight, ih, ih <= screen.availHeight);
        chk('outerWidth>=innerWidth', '>= ' + iw, ow, num(ow) && ow >= iw);
        chk('outerWidth<=screen.width', '<= ' + screen.width, ow, num(ow) && ow <= screen.width);
        chk('outerHeight>=innerHeight', '>= ' + ih, oh, num(oh) && oh >= ih);
        chk('outerHeight<=screen.height', '<= ' + screen.height, oh, num(oh) && oh <= screen.height);
        chk('devicePixelRatio in (0,4]', '(0,4]', dpr, num(dpr) && dpr > 0 && dpr <= 4);

        // ---- documentElement / viewport sync --------------------------------
        var dw = de.clientWidth, dh = de.clientHeight;
        chk('documentElement.clientWidth synced before geometry touch',
            iw + ' (within 17px scrollbar)', preTouchDW,
            num(preTouchDW) && preTouchDW > 0 && preTouchDW <= iw && (iw - preTouchDW) <= 17);
        chk('documentElement.clientWidth matches innerWidth',
            iw + ' (within 17px scrollbar)', dw,
            num(dw) && dw > 0 && dw <= iw && (iw - dw) <= 17);
        chk('documentElement.clientHeight matches innerHeight',
            ih + ' (within 17px scrollbar)', dh,
            num(dh) && dh > 0 && dh <= ih && (ih - dh) <= 17);
        chk('documentElement.offsetWidth == clientWidth',
            dw, de.offsetWidth, num(de.offsetWidth) && de.offsetWidth === dw);
        chk('documentElement.gBCR.width == offsetWidth',
            de.offsetWidth, de.getBoundingClientRect().width,
            near(de.getBoundingClientRect().width, de.offsetWidth));

        // ---- matchMedia viewport / device family ----------------------------
        function mm(q) { return win.matchMedia(q).matches; }
        chk('matchMedia(min-width: innerWidth)', true, mm('(min-width: ' + iw + 'px)'), mm('(min-width: ' + iw + 'px)') === true);
        chk('matchMedia(max-width: innerWidth)', true, mm('(max-width: ' + iw + 'px)'), mm('(max-width: ' + iw + 'px)') === true);
        chk('matchMedia(width: innerWidth)', true, mm('(width: ' + iw + 'px)'), mm('(width: ' + iw + 'px)') === true);
        chk('matchMedia(min-width: innerWidth+1)', false, mm('(min-width: ' + (iw + 1) + 'px)'), mm('(min-width: ' + (iw + 1) + 'px)') === false);
        chk('matchMedia(min-height: innerHeight)', true, mm('(min-height: ' + ih + 'px)'), mm('(min-height: ' + ih + 'px)') === true);
        chk('matchMedia(height: innerHeight)', true, mm('(height: ' + ih + 'px)'), mm('(height: ' + ih + 'px)') === true);
        chk('matchMedia(device-width: screen.width)', true, mm('(device-width: ' + screen.width + 'px)'), mm('(device-width: ' + screen.width + 'px)') === true);
        chk('matchMedia(device-height: screen.height)', true, mm('(device-height: ' + screen.height + 'px)'), mm('(device-height: ' + screen.height + 'px)') === true);
        chk('matchMedia(resolution: devicePixelRatio)', true, mm('(resolution: ' + dpr + 'dppx)'), mm('(resolution: ' + dpr + 'dppx)') === true);
        var expectPortrait = iw < ih;
        chk('matchMedia(orientation: portrait) matches viewport', expectPortrait,
            mm('(orientation: portrait)'), mm('(orientation: portrait)') === expectPortrait);
        chk('matchMedia(orientation: landscape) matches viewport', !expectPortrait,
            mm('(orientation: landscape)'), mm('(orientation: landscape)') === !expectPortrait);

        // ---- per-element geometry / visibility / observers -------------------
        for (var i = 0; i < elements.length; i++) {
            var el = elements[i];
            var id = el.id;
            if (id === 'html') continue;
            var s = el._spec;
            var expectZero = !!(s.hidden || s.hiddenByAncestor);
            var r = el.getBoundingClientRect();
            var cs = win.getComputedStyle(el);
            if (expectZero) {
                chk(id + '.offsetWidth==0', 0, el.offsetWidth, el.offsetWidth === 0);
                chk(id + '.offsetHeight==0', 0, el.offsetHeight, el.offsetHeight === 0);
                chk(id + '.gBCR.width==0', 0, r.width, near(r.width, 0));
                chk(id + '.gBCR.height==0', 0, r.height, near(r.height, 0));
                chk(id + '.offsetParent==null', 'null', el.offsetParent, el.offsetParent === null);
                chk(id + '.computed display==none', 'none', cs.display, cs.display === 'none');
            } else {
                var isInline = s.display === 'inline';
                chk(id + '.offsetWidth>0', '>0', el.offsetWidth, num(el.offsetWidth) && el.offsetWidth > 0);
                chk(id + '.offsetHeight>0', '>0', el.offsetHeight, num(el.offsetHeight) && el.offsetHeight > 0);
                chk(id + '.gBCR.width==offsetWidth', el.offsetWidth, r.width, near(r.width, el.offsetWidth));
                chk(id + '.gBCR.height==offsetHeight', el.offsetHeight, r.height, near(r.height, el.offsetHeight));
                chk(id + '.computed display!==none', '!=none', cs.display, cs.display !== 'none');
                if (!isInline && id !== 'body') {
                    chk(id + '.clientWidth>0', '>0', el.clientWidth, num(el.clientWidth) && el.clientWidth > 0);
                    chk(id + '.clientWidth<=offsetWidth', '<= ' + el.offsetWidth, el.clientWidth, el.clientWidth <= el.offsetWidth);
                    chk(id + '.scrollWidth>=clientWidth', '>= ' + el.clientWidth, el.scrollWidth, el.scrollWidth >= el.clientWidth);
                    chk(id + '.scrollHeight>=clientHeight', '>= ' + el.clientHeight, el.scrollHeight, el.scrollHeight >= el.clientHeight);
                }
                if (s.visHidden) {
                    chk(id + '.computed visibility==hidden', 'hidden', cs.visibility, cs.visibility === 'hidden');
                }
                if (id !== 'body') {
                    chk(id + '.offsetParent!=null', '!=null', el.offsetParent, el.offsetParent !== null);
                }
            }
            // ResizeObserver entry
            var roEntries = [];
            var ro = new win.ResizeObserver(function (entries) { roEntries = entries; });
            ro.observe(el);
            var re = roEntries[0];
            if (expectZero) {
                chk(id + '.RO width==0', 0, re ? re.contentRect.width : 'no-entry', !!re && near(re.contentRect.width, 0) && near(re.contentRect.height, 0));
            } else {
                chk(id + '.RO width>0 && matches gBCR',
                    r.width, re ? re.contentRect.width : 'no-entry',
                    !!re && re.contentRect.width > 0 && near(re.contentRect.width, r.width)
                    && re.contentRect.height > 0 && near(re.contentRect.height, r.height));
            }
            // IntersectionObserver entry
            var ioEntries = [];
            var io = new win.IntersectionObserver(function (entries) { ioEntries = entries; });
            io.observe(el);
            var ie = ioEntries[0];
            if (expectZero) {
                chk(id + '.IO isIntersecting==false', false, ie ? ie.isIntersecting : 'no-entry', !!ie && ie.isIntersecting === false);
            } else {
                chk(id + '.IO isIntersecting==true && bcr>0',
                    'true/' + r.width, ie ? ie.isIntersecting + '/' + ie.boundingClientRect.width : 'no-entry',
                    !!ie && ie.isIntersecting === true && ie.boundingClientRect.width > 0
                    && near(ie.boundingClientRect.width, r.width));
            }
        }

        // ---- elementFromPoint ------------------------------------------------
        var visibleEl = null;
        for (var e = 0; e < elements.length; e++) {
            var el2 = elements[e];
            if (el2.id === 'html' || el2.id === 'body') continue;
            if (!el2._spec.hidden && !el2._spec.hiddenByAncestor) { visibleEl = el2; break; }
        }
        if (visibleEl) {
            var vr = visibleEl.getBoundingClientRect();
            var cx = vr.x + vr.width / 2, cy = vr.y + vr.height / 2;
            var hit = doc.elementFromPoint(cx, cy);
            var hitOk = !!hit && !(hit._spec && (hit._spec.hidden || hit._spec.hiddenByAncestor));
            if (hit && hit.getBoundingClientRect) {
                var hr = hit.getBoundingClientRect();
                hitOk = hitOk && hr.width > 0 && hr.height > 0 && cx >= hr.x && cx <= hr.x + hr.width && cy >= hr.y && cy <= hr.y + hr.height;
            }
            chk('elementFromPoint(visible center)', visibleEl.id, hit ? hit.id : 'null', hitOk);
            chk('elementFromPoint(visible center) inside viewport', 'center in viewport',
                cx + ',' + cy,
                cx >= 0 && cx <= iw && cy >= 0 && cy <= ih);
        }
        chk('elementFromPoint(-1,-1)==null', 'null', doc.elementFromPoint(-1, -1), doc.elementFromPoint(-1, -1) === null);

        // ---- scrollTo / scrollY ---------------------------------------------
        win.scrollTo(0, 32);
        chk('scrollTo(0,32) -> scrollY==32', 32, win.scrollY, win.scrollY === 32);
        win.scrollTo(0, 0);
        chk('scrollTo(0,0) -> scrollY==0', 0, win.scrollY, win.scrollY === 0);

        return out;
    }

    globalThis.__kyScrapeSetup = __kyScrapeSetup;
    globalThis.__kyScrapeProbe = __kyScrapeProbe;
})();
