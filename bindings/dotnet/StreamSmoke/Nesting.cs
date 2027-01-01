using Foliwarp;

internal static class Nesting
{
    // Use a dedicated thread to exercise a server-sized native stack.
    public static void Check(FoliwarpRenderer renderer, string small)
    {
        Exception? failure = null;
        var worker = new Thread(() =>
        {
            try
            {
                byte[] expected = renderer.Render(small);
                string deep = string.Concat(Enumerable.Repeat("<div>", 1024)) + "Nested";
                using var output = new MemoryStream();
                void Reject(Action render)
                {
                    try { render(); }
                    catch (InvalidOperationException e) when (e.Message.Contains("HTML nesting"))
                    {
                        if (output.Length != 0 || !renderer.Render(small).SequenceEqual(expected))
                            throw new InvalidDataException("Partial output or renderer state leaked");
                        return;
                    }
                    throw new InvalidDataException("Excessive nesting must return an error");
                }

                // The parser adds html and body. Sibling count and markup-looking text
                // have no effect on element depth.
                string atLimit = string.Concat(Enumerable.Repeat("<div>", 62)) + "hello";
                string beyond = "<div>" + atLimit;
                foreach (string display in new[] { "block", "flex", "grid" })
                {
                    string style = "<style>div { display:" + display + " }</style>";
                    if (renderer.Render(style + atLimit).Length == 0)
                        throw new InvalidDataException("Valid nesting failed");
                    Reject(() => renderer.Render(style + beyond));
                }
                string siblings = string.Concat(Enumerable.Repeat("<div></div>", 512));
                renderer.Render("<!--" + deep + "-->" + siblings + "<p>ok</p>");
                Reject(() => renderer.Render(deep));
                Reject(() => renderer.RenderPagedJs(deep));
                Reject(() => renderer.RenderTo(deep, output));
                Reject(() => renderer.RenderPagedJsTo(deep, output));
                Reject(() => renderer.RenderImage(deep));
                Reject(() => renderer.RenderPageImages(deep));
#if !NETFRAMEWORK
                Reject(() => renderer.RenderToAsync(deep, output).GetAwaiter().GetResult());
#endif
            }
            catch (Exception e) { failure = e; }
        }, 1024 * 1024);
        worker.Start();
        worker.Join();
        if (failure is not null) throw new Exception("Nesting check failed", failure);
        Console.WriteLine("PASS nesting rejection and renderer recovery on a 1 MiB worker");
    }
}
