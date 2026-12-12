#!/usr/bin/env python3
"""Generate docs/magnet/og.png (1200x630) for social sharing.

Dark background matching the player page (#0b0e13, accent #5ec8f2).
Every claim on the image is a measured number from the shipped verify
harness — no unmeasured claims. Regenerate with: python3 docs/magnet/make-og.py
"""
import os
from PIL import Image, ImageDraw, ImageFont

HERE = os.path.dirname(os.path.abspath(__file__))
BG = (11, 14, 19)        # --bg
PANEL = (18, 22, 31)     # --panel
LINE = (35, 43, 58)      # --line
TXT = (219, 226, 238)    # --txt
MUT = (139, 150, 169)    # --mut
ACC = (94, 200, 242)     # --acc
ACC2 = (199, 146, 234)   # --acc2
OK = (63, 185, 111)      # --ok

W, H = 1200, 630


def font(name, size):
    return ImageFont.truetype(f"/usr/share/fonts/truetype/dejavu/{name}.ttf", size)


def main():
    img = Image.new("RGB", (W, H), BG)
    d = ImageDraw.Draw(img)

    # faint panel + accent rule
    d.rounded_rectangle([48, 48, W - 48, H - 48], radius=18, fill=PANEL, outline=LINE, width=2)
    d.rectangle([88, 118, 88 + 120, 126], fill=ACC)
    # magnet glyph: simple horseshoe drawn with arcs (no emoji font needed)
    d.arc([W - 220, 84, W - 140, 164], start=180, end=0, fill=ACC, width=14)
    d.rectangle([W - 220, 120, W - 206, 164], fill=ACC)
    d.rectangle([W - 154, 120, W - 140, 164], fill=ACC2)

    f_title = font("DejaVuSans-Bold", 62)
    f_hook = font("DejaVuSans-Bold", 34)
    f_proof = font("DejaVuSans", 27)
    f_small = font("DejaVuSans", 22)

    d.text((88, 150), "Rulite Magnet Player", font=f_title, fill=TXT)
    d.text((88, 245), "139,255 neurons \u2014 a whole fly brain", font=f_hook, fill=ACC)
    d.text((88, 290), "from one link.", font=f_hook, fill=ACC)

    # measured proof (verify-flywire.mjs, median of 15 runs)
    d.text((88, 380), "GROUP BY super-class over 139,255 neurons:  0.528 ms",
           font=f_proof, fill=TXT)
    d.text((88, 424), "Every byte verified by BLAKE3 \u2014 the link is the dataset\u2019s identity.",
           font=f_proof, fill=MUT)

    d.text((88, 520), "aikitllc.github.io/rul-sqlite/magnet/", font=f_small, fill=OK)
    d.text((88, 548), "No server. No account. Open the link, query the brain.",
           font=f_small, fill=MUT)

    out = os.path.join(HERE, "og.png")
    img.save(out, "PNG")
    print(f"wrote {out} {W}x{H}")


if __name__ == "__main__":
    main()
