"""Rebuild an original test font for underline intercepts with fontTools."""
from pathlib import Path

from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen

# The middle of a three-letter run crosses the underline with a 200-unit stem.
font = FontBuilder(1000, isTTF=True)
order = [".notdef", "A", "p"]
font.setupGlyphOrder(order)
font.setupCharacterMap({65: "A", 112: "p"})
glyphs = {}
for name in order:
    pen = TTGlyphPen(None)
    bottom = -250 if name == "p" else 0
    pen.moveTo((0, bottom))
    pen.lineTo((0, 600))
    pen.lineTo((200, 600))
    pen.lineTo((200, bottom))
    pen.closePath()
    glyphs[name] = pen.glyph()
font.setupGlyf(glyphs)
font.setupHorizontalMetrics({name: (600, 0) for name in order})
font.setupHorizontalHeader(ascent=750, descent=-250)
font.setupNameTable({"familyName": "InkProbe", "styleName": "Regular",
                     "fullName": "InkProbe Regular", "psName": "InkProbe-Regular"})
font.setupOS2(sTypoAscender=750, sTypoDescender=-250, usWinAscent=750, usWinDescent=250)
font.setupPost()
font.setupMaxp()
font.font["head"].created = font.font["head"].modified = 3600000000
font.save(Path(__file__).with_name("underline.ttf"))
