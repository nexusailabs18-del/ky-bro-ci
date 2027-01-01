#!/usr/bin/env python3
"""Write the B7 visual-work probe site (pages + fake visual resources).

Usage:
  python3 tools/measure/visual-probes.py OUTDIR

`visual.html` carries 12 visual resources (favicon, font/image preloads,
@font-face, background-image, img/srcset/picture, video+poster, audio, canvas,
inline svg) on top of >16 KiB of prose, so the fastpath floor is cleared and the
question is only whether extraction mode fetches any of them.

`js-rendered.html` builds its text from page JavaScript and also carries an
<img>, so a page that must escalate still shows whether images are pulled.
"""
import os
import sys

PROSE = "".join(
    f"<p>Paragraph {i}: the article body carries real prose so the document clears the size floor "
    f"and tier-0 can answer it without running page scripts.</p>"
    for i in range(140)
)
PAD = "<!-- pad -->" * 40

VISUAL = f"""<!doctype html><html><head><meta charset="utf-8"><title>Visual probe</title>
<link rel="icon" href="favicon.ico">
<link rel="preload" as="font" type="font/woff2" href="pre.woff2">
<link rel="preload" as="image" href="pre.png">
<style>
@font-face {{ font-family: Probe; src: url(font-face.woff2) format("woff2"); }}
body {{ font-family: Probe, sans-serif; }}
.bg {{ background-image: url(bg-image.png); }}
</style></head><body>
<h1>Visual probe</h1>{PROSE}{PAD}
<img src="img1.png" alt="i1" width="10" height="10">
<img src="img2.jpg" alt="i2" srcset="img2b.jpg 2x">
<picture><source srcset="pic.webp" type="image/webp"><img src="pic.png" alt="p"></picture>
<video poster="poster.jpg" width="10" height="10"><source src="clip.mp4" type="video/mp4"></video>
<audio src="clip.mp3"></audio>
<canvas id="c" width="10" height="10"></canvas>
<svg width="10" height="10"><rect width="10" height="10" fill="red"/></svg>
<div class="bg" style="width:10px;height:10px"></div>
</body></html>"""

JS_RENDERED = """<!doctype html><html><head><meta charset="utf-8"><title>JS probe</title>
<link rel="stylesheet" href="styles.css"><link rel="icon" href="favicon.ico"></head>
<body><div id="app">loading</div>
<img src="img1.png" alt="i">
<script>
var d=document.getElementById('app');
d.textContent='';
for(var i=0;i<200;i++){var p=document.createElement('p');
p.textContent='Rendered paragraph '+i+' produced by page JavaScript, which is exactly what extraction mode has to see through.';
d.appendChild(p);}
</script></body></html>"""

ASSETS = {
    "favicon.ico": b"\x00" * 1400,
    "pre.woff2": b"w" * 2000,
    "pre.png": b"p" * 900,
    "font-face.woff2": b"f" * 2100,
    "bg-image.png": b"b" * 800,
    "img1.png": b"i" * 700,
    "img2.jpg": b"j" * 750,
    "img2b.jpg": b"k" * 760,
    "pic.webp": b"w" * 770,
    "pic.png": b"q" * 780,
    "poster.jpg": b"o" * 790,
    "clip.mp4": b"m" * 2000,
    "clip.mp3": b"a" * 1500,
}


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    out = sys.argv[1]
    os.makedirs(out, exist_ok=True)
    with open(os.path.join(out, "visual.html"), "w") as f:
        f.write(VISUAL)
    with open(os.path.join(out, "js-rendered.html"), "w") as f:
        f.write(JS_RENDERED)
    for name, blob in ASSETS.items():
        with open(os.path.join(out, name), "wb") as f:
            f.write(blob)
    print(f"wrote {len(ASSETS) + 2} files to {out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
