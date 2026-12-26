using System.Diagnostics;
using System.Text.Json;
using Foliwarp;

if (args.Length < 3)
    throw new ArgumentException("Pass one INPUT OUTPUT [fonts...] or check DIRECTORY WORKERS ROUNDS [fonts...]");
if (args[0] == "one")
{
    using var single = new FoliwarpRenderer(args[3..]);
    using var output = new FileStream(args[2], FileMode.CreateNew, FileAccess.Write);
    output.Write(single.Render(File.ReadAllText(args[1])));
    return;
}
if (args[0] != "check" || args.Length < 4) throw new ArgumentException("Unknown command");
int workers = int.Parse(args[2]), rounds = int.Parse(args[3]);
if (workers < 1 || rounds < 1) throw new ArgumentOutOfRangeException();
var cases = Directory.GetFiles(args[1], "*.html").Order(StringComparer.Ordinal)
    .Select(path => (Html: File.ReadAllText(path), Expected: File.ReadAllBytes(Path.ChangeExtension(path, "pdf"))))
    .ToArray();
if (cases.Length == 0) throw new InvalidOperationException("No fixtures");
using var renderer = new FoliwarpRenderer(args[4..]);
void Check(int n)
{
    var item = cases[n % cases.Length];
    byte[] actual = renderer.Render(item.Html);
    if (!actual.AsSpan().SequenceEqual(item.Expected))
        throw new InvalidDataException($"Mismatch at input {n % cases.Length}");
}

// All workers share the renderer. Validate every result against the CLI.
var times = new double[checked(workers * rounds)];
using var ready = new CountdownEvent(workers);
using var start = new ManualResetEventSlim(false);
var tasks = Enumerable.Range(0, workers).Select(id => Task.Factory.StartNew(() =>
{
    try { for (int i = 0; i < 8; i++) Check(id + i); }
    finally { ready.Signal(); }
    start.Wait();
    for (int i = 0; i < rounds; i++)
    {
        long t = Stopwatch.GetTimestamp();
        Check(id + i);
        times[id * rounds + i] = Stopwatch.GetElapsedTime(t).TotalMilliseconds;
    }
}, TaskCreationOptions.LongRunning)).ToArray();
using var process = Process.GetCurrentProcess();
ready.Wait();
var cpu = process.TotalProcessorTime;
var watch = Stopwatch.StartNew();
start.Set();
Task.WaitAll(tasks);
watch.Stop();
process.Refresh();
double cpuMs = (process.TotalProcessorTime - cpu).TotalMilliseconds;
Console.WriteLine(JsonSerializer.Serialize(new { elapsed = watch.Elapsed.TotalMilliseconds, cpu = cpuMs, times }));

static void Expect<T>(Action action) where T : Exception
{
    try { action(); }
    catch (T) { return; }
    throw new InvalidOperationException($"Expected {typeof(T).Name}");
}
Expect<InvalidOperationException>(() => renderer.Render(""));
Expect<InvalidOperationException>(() => { using var missing = new FoliwarpRenderer("missing-font-for-test.ttf"); });
Check(0);
renderer.Dispose();
Expect<ObjectDisposedException>(() => renderer.Render(cases[0].Html));
