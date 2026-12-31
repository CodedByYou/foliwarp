// Pass a font to run the checks. To keep the images of a file of your own:
// ImageSmoke FONT FILE.html FOLDER DPI
using Foliwarp;

static void Check(bool condition)
{
    if (!condition) throw new InvalidDataException("Unexpected page image");
}

static void Expect<T>(Action action) where T : Exception
{
    try { action(); }
    catch (T) { return; }
    throw new Exception($"Expected {typeof(T).Name}");
}

// Width and height, from the first chunk of a complete PNG file.
static (int Width, int Height) Size(byte[] png)
{
    int Number(int at) => png[at] << 24 | png[at + 1] << 16 | png[at + 2] << 8 | png[at + 3];
    Check(png.Take(8).SequenceEqual(new byte[] { 0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a }));
    Check(png.Skip(png.Length - 8).Take(4).SequenceEqual(new byte[] { 0x49, 0x45, 0x4e, 0x44 }));
    return (Number(16), Number(20));
}

if (args.Length == 0) throw new ArgumentException("Pass a font path");
using var renderer = new FoliwarpRenderer(args[0]);
if (args.Length == 4)
{
    string source = File.ReadAllText(args[1]);
    float dpi = float.Parse(args[3], System.Globalization.CultureInfo.InvariantCulture);
    int number = 0;
    foreach (byte[] page in renderer.RenderPageImages(source, dpi))
        File.WriteAllBytes(Path.Combine(args[2], $"page-{++number}.png"), page);
    File.WriteAllBytes(Path.Combine(args[2], "all.png"), renderer.RenderImage(source, dpi));
    Console.WriteLine($"{number} pages");
    return;
}

const string html = "<!doctype html><style>@page{size:300px 200px;margin:20px}body{font:16px Arial}section{break-after:page}</style>" +
    "<section>Invoice 1</section><section style='color:#c00'>Invoice 2</section><p>Total</p>";
var pages = renderer.RenderPageImages(html);
Check(pages.Count == 3 && pages.All(page => Size(page) == (300, 200)));
Check(!pages[0].SequenceEqual(pages[1]) && !pages[1].SequenceEqual(pages[2]));
var one = renderer.RenderImage(html);
Check(Size(one) == (300, 600));
Check(Size(renderer.RenderImage(html, 192)) == (600, 1200));
Check(renderer.RenderPageImages(html, 192).All(page => Size(page) == (600, 400)));
var paged = renderer.RenderPagedJsPageImages(html);
Check(paged.Count == 3 && Size(renderer.RenderPagedJsImage(html)) == (300, 600));

// PDFs and images share one renderer across threads.
var pdf = renderer.Render(html);
Parallel.For(0, 64, i =>
{
    switch (i % 3)
    {
        case 0: Check(renderer.RenderImage(html).SequenceEqual(one)); break;
        case 1:
            var again = renderer.RenderPageImages(html);
            Check(again.Count == 3 && again.Zip(pages, (a, b) => a.SequenceEqual(b)).All(same => same));
            break;
        default: Check(renderer.Render(html).SequenceEqual(pdf)); break;
    }
});

foreach (var draw in new Action<string, float>[] { (h, dpi) => renderer.RenderPageImages(h, dpi), (h, dpi) => renderer.RenderImage(h, dpi) })
{
    Expect<ArgumentNullException>(() => draw(null!, 96));
    Expect<InvalidOperationException>(() => draw("", 96));
    foreach (float dpi in new[] { 0, -96, float.NaN, float.PositiveInfinity })
        Expect<ArgumentOutOfRangeException>(() => draw(html, dpi));
    // Hundreds of gigabytes: an error, not the end of the process.
    foreach (float dpi in new[] { 100_000f, float.MaxValue })
        Expect<InvalidOperationException>(() => draw(html, dpi));
}
Check(renderer.RenderImage(html).SequenceEqual(one));
renderer.Dispose();
Expect<ObjectDisposedException>(() => renderer.RenderPageImages(html));
Expect<ObjectDisposedException>(() => renderer.RenderImage(html));
Console.WriteLine("Page image checks passed.");
