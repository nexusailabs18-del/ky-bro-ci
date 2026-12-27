// KYVELIX-WKA20 — canvas PNG encoder probe (fp-owned).
//
// Runs the persona prelude's LIVE encoder seam (`__kyInt.__kyC2Png` /
// `__kyInt.__kyC2PngB64`, the functions cdp's HTMLCanvasElement.toDataURL
// reads at call time) over four synthetic 240x60 canvases, then decodes each
// emitted PNG back to RGBA — a self-contained fixed-Huffman inflater plus the
// five PNG unfilters — and compares the bytes with the input.
//
// Returns JSON: [{ name, urlLen, b64Len, pngLen, pixelsEqual, deterministic,
//                  signature, chunkTypes, filters, adlerOk }]
(function () {
  'use strict';
  var W = 240, H = 60;

  function make(fn) {
    var b = new Uint8Array(W * H * 4);
    for (var y = 0; y < H; y++) {
      for (var x = 0; x < W; x++) {
        var i = (y * W + x) * 4, c = fn(x, y);
        b[i] = c[0]; b[i + 1] = c[1]; b[i + 2] = c[2]; b[i + 3] = c[3];
      }
    }
    return b;
  }

  // ---- fixed-Huffman inflate (zlib stream) --------------------------------
  function inflate(z) {
    var pos = 0;                      // bit position
    function bit() { var v = (z[pos >> 3] >> (pos & 7)) & 1; pos++; return v; }
    function bits(n) { var v = 0; for (var i = 0; i < n; i++) v |= bit() << i; return v; }
    var cmf = z[0], flg = z[1];
    pos = 16;
    var out = [], outLen = 0;
    var LB = [3,4,5,6,7,8,9,10,11,13,15,17,19,23,27,31,35,43,51,59,67,83,99,115,131,163,195,227,258];
    var LE = [0,0,0,0,0,0,0,0,1,1,1,1,2,2,2,2,3,3,3,3,4,4,4,4,5,5,5,5,0];
    var DB = [1,2,3,4,5,7,9,13,17,25,33,49,65,97,129,193,257,385,513,769,1025,1537,2049,3073,4097,6145,8193,12289,16385,24577];
    var DE = [0,0,0,0,1,1,2,2,3,3,4,4,5,5,6,6,7,7,8,8,9,9,10,10,11,11,12,12,13,13];
    // canonical fixed literal/length codes (MSB-first codes, stream = MSB first)
    var litTab = {};
    var v;
    for (v = 0; v < 144; v++) litTab[8 * 65536 + (0x30 + v)] = v;
    for (v = 144; v < 256; v++) litTab[9 * 65536 + (0x190 + (v - 144))] = v;
    for (v = 256; v < 280; v++) litTab[7 * 65536 + (v - 256)] = v;
    for (v = 280; v < 288; v++) litTab[8 * 65536 + (0xC0 + (v - 280))] = v;
    var final = 0;
    while (!final) {
      final = bit();
      var btype = bits(2);
      if (btype === 0) return { err: 'stored block (expected real compression)' };
      if (btype === 2) return { err: 'dynamic block (not emitted)' };
      for (;;) {
        var code = 0, len = 0, sym = -1;
        while (len < 9) { code = (code << 1) | bit(); len++; var t = litTab[len * 65536 + code]; if (t !== undefined) { sym = t; break; } }
        if (sym < 0) return { err: 'bad lit code' };
        if (sym < 256) { out.push(sym); outLen++; continue; }
        if (sym === 256) break;
        var lc = sym - 257;
        var l = LB[lc] + (LE[lc] ? bits(LE[lc]) : 0);
        var dc = 0; for (var i2 = 0; i2 < 5; i2++) dc = (dc << 1) | bit();
        if (dc > 29) return { err: 'bad dist code' };
        var dist = DB[dc] + (DE[dc] ? bits(DE[dc]) : 0);
        if (dist > outLen) return { err: 'dist past start' };
        for (var k = 0; k < l; k++) { out.push(out[outLen - dist]); outLen++; }
      }
    }
    var a = 1, b = 0;
    for (var i3 = 0; i3 < outLen; i3++) { a = (a + out[i3]) % 65521; b = (b + a) % 65521; }
    var ad = ((b << 16) | a) >>> 0;
    var adz = ((z[z.length - 4] << 24) | (z[z.length - 3] << 16) | (z[z.length - 2] << 8) | z[z.length - 1]) >>> 0;
    return { data: out, cmf: cmf, flg: flg, adlerOk: (ad === adz), adler: ad };
  }

  function paeth(a, b, c) {
    var p = a + b - c, pa = p > a ? p - a : a - p, pb = p > b ? p - b : b - p, pc = p > c ? p - c : c - p;
    return (pa <= pb && pa <= pc) ? a : (pb <= pc ? b : c);
  }

  function parsePng(png) {
    var sig = png[0] === 0x89 && png[1] === 0x50 && png[2] === 0x4E && png[3] === 0x47 &&
              png[4] === 0x0D && png[5] === 0x0A && png[6] === 0x1A && png[7] === 0x0A;
    var i = 8, types = [], ihdr = null, idat = [];
    while (i + 8 <= png.length) {
      var ln = ((png[i] << 24) | (png[i + 1] << 16) | (png[i + 2] << 8) | png[i + 3]) >>> 0;
      var t = String.fromCharCode(png[i + 4], png[i + 5], png[i + 6], png[i + 7]);
      types.push(t);
      var data = png.slice(i + 8, i + 8 + ln);
      if (t === 'IHDR') ihdr = data;
      else if (t === 'IDAT') idat = idat.concat(Array.prototype.slice.call(data));
      i += 12 + ln;
    }
    var w = ((ihdr[0] << 24) | (ihdr[1] << 16) | (ihdr[2] << 8) | ihdr[3]) >>> 0;
    var h = ((ihdr[4] << 24) | (ihdr[5] << 16) | (ihdr[6] << 8) | ihdr[7]) >>> 0;
    return { sig: sig, types: types, w: w, h: h, depth: ihdr[8], colorType: ihdr[9], idat: idat };
  }

  function unfilter(raw, w, h) {
    var stride = w * 4, out = new Uint8Array(stride * h), prev = new Uint8Array(stride), filters = [];
    for (var y = 0; y < h; y++) {
      var ft = raw[y * (stride + 1)];
      filters.push(ft);
      var line = new Uint8Array(stride);
      for (var k = 0; k < stride; k++) {
        var v = raw[y * (stride + 1) + 1 + k];
        var a = k >= 4 ? line[k - 4] : 0, b = prev[k], c = k >= 4 ? prev[k - 4] : 0;
        if (ft === 1) v = (v + a) & 255;
        else if (ft === 2) v = (v + b) & 255;
        else if (ft === 3) v = (v + ((a + b) >> 1)) & 255;
        else if (ft === 4) v = (v + paeth(a, b, c)) & 255;
        else if (ft !== 0) return { err: 'bad filter ' + ft };
        line[k] = v;
      }
      out.set(line, y * stride);
      prev = line;
    }
    return { data: out, filters: filters };
  }

  function b64len(u) { return u.length - u.indexOf(',') - 1; }

  var cases = {
    blank: make(function () { return [0, 0, 0, 0]; }),
    fillSolid: make(function () { return [0x33, 0x99, 0xcc, 255]; }),
    fillWhite: make(function () { return [255, 255, 255, 255]; }),
    fillQuad: make(function (x, y) {
      return x < 120 ? (y < 30 ? [255, 0, 0, 255] : [0, 0, 255, 255])
                     : (y < 30 ? [0, 255, 0, 255] : [0, 0, 0, 255]);
    }),
    text: make(function (x, y) {
      var on = (y >= 18 && y < 36 && x >= 8 && x < 200 && ((x >> 2) % 3 !== 0) && ((y >> 2) % 4 !== 0));
      return on ? [0, 0, 0, 255] : [255, 255, 255, 255];
    })
  };

  var I = globalThis[Symbol.for('kyvelix.internal')];
  var out = [];
  for (var name in cases) {
    var src = cases[name];
    var png = I.__kyC2Png(src, W, H);
    var b64 = I.__kyC2PngB64(src, W, H);
    var meta = parsePng(png);
    var inf = inflate(new Uint8Array(meta.idat));
    var unf = inf.err ? inf : unfilter(inf.data, meta.w, meta.h);
    var equal = false, checked = 0;
    if (!unf.err && unf.data && unf.data.length === src.length) {
      equal = true;
      for (var i = 0; i < src.length; i++) { checked++; if (unf.data[i] !== src[i]) { equal = false; break; } }
    }
    var png2 = I.__kyC2Png(src, W, H);
    var det = png2.length === png.length;
    if (det) for (var j = 0; j < png.length; j++) { if (png2[j] !== png[j]) { det = false; break; } }
    out.push({
      name: name,
      pngLen: png.length,
      b64Len: b64.length,
      urlLen: b64.length + 22,
      pixelsEqual: equal,
      checkedBytes: checked,
      deterministic: det,
      signature: meta.sig,
      ihdr: [meta.w, meta.h, meta.depth, meta.colorType],
      chunkTypes: meta.types.join(','),
      filters: unf.filters ? unf.filters.join('') : '',
      distinctFilters: unf.filters ? Array.from(new Set(unf.filters)).sort().join('') : '',
      adlerOk: !!inf.adlerOk,
      inflateErr: inf.err || unf.err || null
    });
  }
  return JSON.stringify(out);
})();
