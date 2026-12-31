"""Rebuild the small, original test font with fonttools. No system fonts required."""
from pathlib import Path

from fontTools.feaLib.builder import addOpenTypeFeaturesFromString
from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen

font = FontBuilder(1000, isTTF=True)
cmap = {i: f"g{i}" for i in range(32, 127)}
order = [".notdef", *cmap.values(), "fi"]
font.setupGlyphOrder(order)
font.setupCharacterMap(cmap)
glyphs = {}
for i, name in enumerate(order):
    pen = TTGlyphPen(None)
    if name != "g32":
        width = 100 + 3 * i
        pen.moveTo((0, 0))
        pen.lineTo((0, 600))
        pen.lineTo((width, 600))
        pen.lineTo((width, 0))
        pen.closePath()
    glyphs[name] = pen.glyph()
font.setupGlyf(glyphs)
font.setupHorizontalMetrics({name: (600, 0) for name in order})
font.setupHorizontalHeader(ascent=800, descent=-200)
font.setupNameTable({"familyName": "PairTest", "styleName": "Regular",
                     "fullName": "PairTest Regular", "psName": "PairTest-Regular"})
font.setupOS2(sTypoAscender=800, sTypoDescender=-200, usWinAscent=800, usWinDescent=200)
font.setupPost()
font.setupMaxp()
addOpenTypeFeaturesFromString(font.font, """
languagesystem DFLT dflt;
languagesystem latn dflt;
feature liga { sub g102 g105 by fi; } liga;
feature kern { pos g49 g49 -140; } kern;
""")
font.font["head"].created = font.font["head"].modified = 3600000000
font.save(Path(__file__).with_name("pairs.ttf"))
