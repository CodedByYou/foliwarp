using System;
using System.IO;
using System.Linq;
using System.Text;
using System.Threading.Tasks;
using Foliwarp;

internal static class Program
{
    static void Expect<T>(Action action) where T : Exception
    {
        try { action(); }
        catch (T) { return; }
        throw new Exception("Expected " + typeof(T).Name);
    }

    static void Main(string[] args)
    {
        const string html = "<!doctype html><meta charset=utf-8><style>body{font:16px Arial}</style><p>Invoice 123</p><p dir='rtl'>فاتورة</p>";
        var font = args.Length > 0 ? args[0] : Path.Combine(
            Environment.GetFolderPath(Environment.SpecialFolder.Fonts), "arial.ttf");
        using (var renderer = new FoliwarpRenderer(font))
        {
            var expected = renderer.Render(html);
            if (Encoding.ASCII.GetString(expected, 0, 5) != "%PDF-") throw new InvalidDataException();
            if (args.Length > 1 && !File.ReadAllBytes(args[1]).SequenceEqual(expected))
                throw new InvalidDataException("CLI and managed render differ.");
            var paged = renderer.RenderPagedJs(html);
            if (Encoding.ASCII.GetString(paged, 0, 5) != "%PDF-") throw new InvalidDataException();
            Parallel.For(0, 32, i =>
            {
                if (!renderer.RenderPagedJs(html).SequenceEqual(paged)) throw new InvalidDataException();
                if (!renderer.Render(html).SequenceEqual(expected)) throw new InvalidDataException();
            });
            Expect<ArgumentNullException>(() => renderer.Render(null));
            Expect<InvalidOperationException>(() => renderer.Render(""));
            Expect<EncoderFallbackException>(() => renderer.Render("\ud800"));
            Expect<ArgumentException>(() => renderer.Render(new string('ا', 15 * 1024 * 1024 / 2 + 1)));
            renderer.Dispose();
            Expect<ObjectDisposedException>(() => renderer.Render(html));
        }
        Console.WriteLine("Framework smoke passed with 32 concurrent render checks.");
    }
}
