using Foliwarp;
using System.Text;

static void Check(bool condition)
{
    if (!condition) throw new InvalidDataException("Unexpected PDF stream behavior");
}

static void Expect<T>(Action action) where T : Exception
{
    try { action(); }
    catch (T) { return; }
    throw new Exception($"Expected {typeof(T).Name}");
}

if (args.Length == 0) throw new ArgumentException("Pass at least one font path");
using var renderer = new FoliwarpRenderer(args);
const string small = "<!doctype html><p>Invoice 123</p>";
string large = "<!doctype html><style>body {font: 16px Arial} p {break-after:page}</style>" +
    string.Concat(Enumerable.Range(0, 150).Select(i => $"<p>Invoice {i} · فاتورة</p>"));
var expected = renderer.Render(large);
Check(expected.Length > 65536);

using (var output = new Sink())
{
    output.WriteByte(42);
    output.OnFirstWrite = () => renderer.RenderPagedJsTo(small, Stream.Null);
    renderer.RenderTo(large, output);
    Check(output.CanWrite && output.Writes > 1 && output.ToArray().Skip(1).SequenceEqual(expected));
    output.WriteByte(43);
}
using (var interrupted = new Sink { FailOn = 2 })
{
    Expect<IOException>(() => renderer.RenderTo(large, interrupted));
    Check(interrupted.CanWrite && interrupted.Length > 0 && interrupted.Length < expected.Length);
}
using (var untouched = new MemoryStream())
{
    Expect<ArgumentNullException>(() => renderer.RenderTo(null!, untouched));
    Expect<ArgumentNullException>(() => renderer.RenderTo(small, null!));
    Expect<InvalidOperationException>(() => renderer.RenderPagedJsTo("", untouched));
    Expect<EncoderFallbackException>(() => renderer.RenderTo("\ud800", untouched));
    Expect<ArgumentException>(() => renderer.RenderTo(new string('ا', 15 * 1024 * 1024 / 2 + 1), untouched));
    Check(untouched.Length == 0);
}
using (var readOnly = new MemoryStream(new byte[1], writable: false))
    Expect<ArgumentException>(() => renderer.RenderTo(small, readOnly));

Parallel.For(0, 64, i =>
{
    string html = small + $"<b>{i}</b>";
    using var output = new Sink();
    if (i % 2 == 0)
    {
        renderer.RenderTo(html, output);
        Check(output.ToArray().SequenceEqual(renderer.Render(html)));
    }
    else
    {
        renderer.RenderPagedJsTo(html, output);
        Check(output.ToArray().SequenceEqual(renderer.RenderPagedJs(html)));
    }
});

using (var last = new Sink { OnFirstWrite = renderer.Dispose })
{
    renderer.RenderTo(large, last);
    Check(last.ToArray().SequenceEqual(expected));
    Expect<ObjectDisposedException>(() => renderer.RenderTo(small, last));
}
Console.WriteLine("Stream smoke passed.");

// Exercise a forward-only sink that implements the byte-array Stream contract.
sealed class Sink : Stream
{
    private readonly MemoryStream bytes = new();
    public Action? OnFirstWrite;
    public int FailOn;
    public int Writes;
    public byte[] ToArray() => bytes.ToArray();
    public override bool CanWrite => bytes.CanWrite;
    public override bool CanRead => false;
    public override bool CanSeek => false;
    public override long Length => bytes.Length;
    public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }
    public override void Flush() => throw new InvalidOperationException("Caller owns flushing");
    public override void Write(byte[] buffer, int offset, int count)
    {
        if (count > 65536) throw new InvalidOperationException("Unbounded write");
        if (++Writes == FailOn) throw new IOException("Simulated write failure");
        var callback = OnFirstWrite;
        OnFirstWrite = null;
        callback?.Invoke();
        bytes.Write(buffer, offset, count);
    }
    protected override void Dispose(bool disposing)
    {
        if (disposing) bytes.Dispose();
        base.Dispose(disposing);
    }
    public override int Read(byte[] buffer, int offset, int count) => throw new NotSupportedException();
    public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
    public override void SetLength(long value) => throw new NotSupportedException();
}
