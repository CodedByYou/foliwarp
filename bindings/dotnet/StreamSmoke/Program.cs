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
// The separate NuGet install job also exercises older packages that predate this guard.
if (Environment.GetEnvironmentVariable("FOLIWARP_TEST_NESTING") == "1")
    Nesting.Check(renderer, small);
// Build a multi-chunk input even when font subsetting or compression
// makes a particular page count fit in one callback.
string large;
byte[] expected;
int pages = 150;
do
{
    large = "<!doctype html><style>body {font: 16px Arial} p {break-after:page}</style>" +
        string.Concat(Enumerable.Range(0, pages).Select(i => $"<p>Invoice {i} · فاتورة</p>"));
    expected = renderer.Render(large);
    pages *= 2;
} while (expected.Length <= 65536 && pages <= 1200);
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

#if !NETFRAMEWORK
// The byte count can differ from the character count and the rental capacity.
// Leave no padding in the markup passed through the native ABI.
foreach (int size in new[] { 1023, 1024, 1025, 65535, 65536, 65537, 131071, 131072, 131073 })
{
    const string start = "<!doctype html><!--";
    const string end = "--><p>Invoice · فاتورة</p>";
    string html = start + new string('z', size - Encoding.UTF8.GetByteCount(start + end)) + end;
    using var sink = new AsyncSink();
    await renderer.RenderToAsync(html, sink);
    Check(sink.Bytes.SequenceEqual(renderer.Render(start + end)));
}

static async Task ExpectAsync<T>(Func<Task> action) where T : Exception
{
    try { await action(); }
    catch (T) { return; }
    throw new Exception($"Expected {typeof(T).Name}");
}

using (var output = new AsyncSink())
{
    await renderer.RenderToAsync(large, output);
    Check(output.Writes > 1 && output.CanWrite && output.Bytes.SequenceEqual(expected));
}
// Reenter on the same thread during a native callback.
using (var nested = new MemoryStream())
using (var outer = new AsyncSink
{
    Gate = Task.CompletedTask,
    AfterFirst = () => renderer.RenderToAsync(small, nested).GetAwaiter().GetResult()
})
{
    await renderer.RenderToAsync(large, outer);
    Check(nested.ToArray().SequenceEqual(renderer.Render(small)));
    Check(outer.Bytes.SequenceEqual(expected));
}

// Simulate a reader that has accepted no bytes by the time native output
// finishes. Each request owns its storage until the stream consumes it.
var gate = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
using (var stalled = new AsyncSink { Gate = gate.Task })
using (var cancelled = new AsyncSink { Gate = gate.Task })
using (var broken = new AsyncSink { Gate = gate.Task, FailOn = 1 })
using (var stop = new CancellationTokenSource())
{
    Task ready = renderer.RenderToAsync(large, stalled);
    Task abort = renderer.RenderPagedJsToAsync(large, cancelled, stop.Token);
    Task fail = renderer.RenderToAsync(large, broken);
    Check(!ready.IsCompleted && stalled.Starts == 1 && cancelled.Starts == 1 && broken.Starts == 1);
    stop.Cancel();
    await ExpectAsync<OperationCanceledException>(() => abort);
    Check(cancelled.Writes == 0 && cancelled.Starts == 1);
    renderer.RenderTo(small, Stream.Null);
    gate.SetResult();
    await ExpectAsync<IOException>(() => fail);
    Check(broken.Starts == 1);
    await ready;
    Check(stalled.Writes > 1 && stalled.Bytes.SequenceEqual(expected));
}

using (var untouched = new AsyncSink())
{
    await ExpectAsync<OperationCanceledException>(() =>
        renderer.RenderToAsync(small, untouched, new CancellationToken(true)));
    await ExpectAsync<InvalidOperationException>(() => renderer.RenderToAsync("", untouched));
    await ExpectAsync<ArgumentNullException>(() => renderer.RenderToAsync(small, null!));
    using var readOnly = new MemoryStream(new byte[1], writable: false);
    await ExpectAsync<ArgumentException>(() => renderer.RenderToAsync(small, readOnly));
    Check(untouched.Writes == 0);
}
using (var cancel = new CancellationTokenSource())
using (var partial = new AsyncSink { AfterFirst = cancel.Cancel })
{
    await ExpectAsync<OperationCanceledException>(() =>
        renderer.RenderPagedJsToAsync(large, partial, cancel.Token));
    Check(partial.Writes == 1 && partial.CanWrite);
}
using (var interrupted = new AsyncSink { FailOn = 2 })
{
    await ExpectAsync<IOException>(() => renderer.RenderToAsync(large, interrupted));
    Check(interrupted.Writes == 2 && interrupted.CanWrite);
}
await Parallel.ForEachAsync(Enumerable.Range(0, 32), new ParallelOptions { MaxDegreeOfParallelism = 8 },
    async (i, token) =>
    {
        string html = small + $"<p>request {i}</p>";
        using var output = new AsyncSink();
        await renderer.RenderPagedJsToAsync(html, output, token);
        Check(output.Bytes.SequenceEqual(renderer.RenderPagedJs(html)));
    });
using (var other = new FoliwarpRenderer(args))
using (var lastAsync = new AsyncSink { AfterFirst = other.Dispose })
{
    await other.RenderToAsync(large, lastAsync);
    Check(lastAsync.Bytes.SequenceEqual(expected));
    await ExpectAsync<ObjectDisposedException>(() => other.RenderToAsync(small, lastAsync));
}
#endif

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

#if !NETFRAMEWORK
sealed class AsyncSink : Stream
{
    private readonly MemoryStream bytes = new();
    public Action? AfterFirst;
    public Task? Gate;
    public int Starts;
    public int FailOn;
    public int Writes;
    public byte[] Bytes => bytes.ToArray();
    public override async ValueTask WriteAsync(ReadOnlyMemory<byte> buffer, CancellationToken token = default)
    {
        if (buffer.Length > 65536) throw new InvalidOperationException("Unbounded write");
        Starts++;
        if (Gate is null) await Task.Yield();
        else await Gate.WaitAsync(token);
        token.ThrowIfCancellationRequested();
        if (++Writes == FailOn) throw new IOException("Simulated write failure");
        bytes.Write(buffer.Span);
        if (Writes == 1) AfterFirst?.Invoke();
    }
    public override bool CanWrite => bytes.CanWrite;
    public override bool CanRead => false;
    public override bool CanSeek => false;
    public override void Flush() => throw new InvalidOperationException("Unexpected flush");
    public override void Write(byte[] b, int i, int n) => throw new InvalidOperationException("Sync I/O");
    protected override void Dispose(bool disposing)
    {
        if (disposing) bytes.Dispose();
        base.Dispose(disposing);
    }
    public override long Length => throw new NotSupportedException();
    public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }
    public override int Read(byte[] b, int i, int n) => throw new NotSupportedException();
    public override long Seek(long n, SeekOrigin o) => throw new NotSupportedException();
    public override void SetLength(long n) => throw new NotSupportedException();
}
#endif
