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

# The fixed label may have nominal glyphs covered by optional features.
# X followed by a one, however, actually changes the glyph for X.
addOpenTypeFeaturesFromString(font.font, """
languagesystem DFLT dflt;
languagesystem latn dflt;
feature c2sc { sub g79 by g111; } c2sc;
feature smcp { sub g114 by g82; } smcp;
feature cpsp { pos g79 30; } cpsp;
feature ccmp {
    lookup fixedSpace { sub g32' [g65 g66] by g90; } fixedSpace;
    lookup variableX { sub g88' [g49 g50] by g90; } variableX;
} ccmp;
feature kern { pos g49 g49 -140; } kern;
""")
font.save(Path(__file__).with_name("templates.ttf"))

# Power-of-two design units exercise exact 16.16 placement. Keep the
# contextual digit substitutions and non-nominal "11" pair above.
from fontTools.ttLib.scaleUpem import scale_upem
scale_upem(font.font, 2048)
font.save(Path(__file__).with_name("binary-pairs.ttf"))
