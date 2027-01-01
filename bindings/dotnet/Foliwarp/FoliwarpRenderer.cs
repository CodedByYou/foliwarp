using Microsoft.Win32.SafeHandles;
using System.Runtime.InteropServices;
using System.Runtime.ExceptionServices;
using System.Text;
#if NETFRAMEWORK
using System.Runtime.Serialization.Json;
#else
using System.Buffers;
using System.Text.Json;
#endif

namespace Foliwarp;

/// <summary>Reusable native renderer for trusted, self-contained HTML.</summary>
public sealed class FoliwarpRenderer : IDisposable
{
    private const string Library = "foliwarp_native";
    private readonly RendererHandle handle = new();
    private static readonly Encoding Utf8 = new UTF8Encoding(false, true);

    [StructLayout(LayoutKind.Sequential)]
    private struct NativeBuffer
    {
        public IntPtr Data;
        public nuint Length;
    }

    private sealed class RendererHandle : SafeHandleZeroOrMinusOneIsInvalid
    {
        internal RendererHandle() : base(ownsHandle: true) { }
        internal void Initialize(IntPtr pointer) => SetHandle(pointer);
        protected override bool ReleaseHandle()
        {
            fw_destroy(handle);
            return true;
        }
    }

    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern uint fw_abi_version();

    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern int fw_create([In] byte[] json, nuint length, out IntPtr renderer, out NativeBuffer result);

    // SafeHandle keeps the font bundle alive until the last in-flight call returns.
    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern int fw_render(RendererHandle renderer, [In] byte[] html, nuint length, out NativeBuffer result);

    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern int fw_render_paged_js(RendererHandle renderer, [In] byte[] html, nuint length, out NativeBuffer result);

    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern int fw_render_to(RendererHandle renderer, [In] byte[] html, nuint length,
        int pagedJs, WriteCallback write, IntPtr context, out NativeBuffer result);

    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern int fw_render_images(RendererHandle renderer, [In] byte[] html, nuint length,
        int pagedJs, float dpi, WriteCallback write, IntPtr context, out NativeBuffer result);

    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern int fw_render_image(RendererHandle renderer, [In] byte[] html, nuint length,
        int pagedJs, float dpi, out NativeBuffer result);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int WriteCallback(IntPtr context, IntPtr data, nuint length);

    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern void fw_buffer_free(NativeBuffer result);

    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern void fw_destroy(IntPtr renderer);

    /// <summary>Load local fonts once. The renderer can serve concurrent calls.</summary>
    public FoliwarpRenderer(params string[] fontPaths)
    {
        if (fontPaths is null) throw new ArgumentNullException(nameof(fontPaths));
#if NETFRAMEWORK
        if (IntPtr.Size != 8)
            throw new PlatformNotSupportedException("Foliwarp requires an x64 process on Windows.");
#else
        var arch = RuntimeInformation.ProcessArchitecture;
        if (!(OperatingSystem.IsMacOS() && arch == Architecture.Arm64) &&
            !(OperatingSystem.IsWindows() && arch == Architecture.X64) &&
            !(OperatingSystem.IsLinux() && arch is Architecture.X64 or Architecture.Arm64))
            throw new PlatformNotSupportedException("Foliwarp requires macOS arm64, Windows x64 or GNU/Linux x64 or arm64.");
#endif
        if (fw_abi_version() != 1)
            throw new InvalidOperationException("Unsupported Foliwarp native ABI.");
#if NETFRAMEWORK
        using var stream = new MemoryStream();
        new DataContractJsonSerializer(typeof(string[])).WriteObject(stream, fontPaths);
        byte[] paths = stream.ToArray();
#else
        byte[] paths = JsonSerializer.SerializeToUtf8Bytes(fontPaths);
#endif
        int status = fw_create(paths, (nuint)paths.Length, out var pointer, out var result);
        handle.Initialize(pointer);
        CopyAndFree(status, result);
    }

    /// <summary>Return a managed PDF byte array. Input is limited to 15 MiB of UTF-8.</summary>
    public byte[] Render(string html) => RenderCore(html, false);

    /// <summary>Render using Paged.js CSS conventions. Scripts do not run.</summary>
    public byte[] RenderPagedJs(string html) => RenderCore(html, true);

    /// <summary>Write PDF object batches synchronously, leaving the stream open and unflushed.</summary>
    /// <remarks>Layout and painting finish before the first write. A write failure can leave partial output.</remarks>
    public void RenderTo(string html, Stream destination) => WritePdf(html, destination, false);

    /// <summary>Write the PDF using Paged.js CSS conventions. Scripts do not run.</summary>
    /// <remarks>Like RenderTo, this leaves the stream open and propagates write failures.</remarks>
    public void RenderPagedJsTo(string html, Stream destination) => WritePdf(html, destination, true);

    /// <summary>Draw every page as a PNG file, in page order.</summary>
    /// <param name="html">The document, limited to 15 MiB of UTF-8.</param>
    /// <param name="dpi">Pixels to the inch. 96 gives one pixel for each CSS pixel.</param>
    public IReadOnlyList<byte[]> RenderPageImages(string html, float dpi = 96) => DrawPages(html, dpi, false);

    /// <summary>Like RenderPageImages, using Paged.js CSS conventions without running scripts.</summary>
    public IReadOnlyList<byte[]> RenderPagedJsPageImages(string html, float dpi = 96) => DrawPages(html, dpi, true);

    /// <summary>Draw the whole document as one PNG file, each page below the one before.</summary>
    /// <remarks>Narrower pages stay in the middle. Many viewers cannot open very tall images.</remarks>
    /// <param name="html">The document, limited to 15 MiB of UTF-8.</param>
    /// <param name="dpi">Pixels to the inch. 96 gives one pixel for each CSS pixel.</param>
    public byte[] RenderImage(string html, float dpi = 96) => DrawDocument(html, dpi, false);

    /// <summary>Like RenderImage, using Paged.js CSS conventions without running scripts.</summary>
    public byte[] RenderPagedJsImage(string html, float dpi = 96) => DrawDocument(html, dpi, true);

    private byte[] DrawDocument(string html, float dpi, bool pagedJs)
    {
        CheckResolution(dpi);
        int status = RenderNative(html, pagedJs, out var result, null, dpi);
        return CopyAndFree(status, result);
    }

    private IReadOnlyList<byte[]> DrawPages(string html, float dpi, bool pagedJs)
    {
        CheckResolution(dpi);
        var pages = new List<byte[]>();
        // Never unwind a managed exception through Rust.
        ExceptionDispatchInfo? failure = null;
        int Keep(IntPtr context, IntPtr data, nuint size)
        {
            try
            {
                pages.Add(Copy(new NativeBuffer { Data = data, Length = size }));
                return 0;
            }
            catch (Exception ex)
            {
                failure = ExceptionDispatchInfo.Capture(ex);
                return 1;
            }
        }

        int status = RenderNative(html, pagedJs, out var result, Keep, dpi);
        try
        {
            failure?.Throw();
            if (status != 0) throw NativeError(result);
        }
        finally { fw_buffer_free(result); }
        return pages;
    }

    private static void CheckResolution(float dpi)
    {
        if (!(dpi > 0) || float.IsInfinity(dpi))
            throw new ArgumentOutOfRangeException(nameof(dpi), "The resolution must be positive.");
    }

    private byte[] RenderCore(string html, bool pagedJs)
    {
        int status = RenderNative(html, pagedJs, out var result);
        return CopyAndFree(status, result);
    }

    private int RenderNative(string html, bool pagedJs, out NativeBuffer result, WriteCallback? write = null,
        float? dpi = null)
    {
        if (html is null) throw new ArgumentNullException(nameof(html));
        if (handle.IsClosed) throw new ObjectDisposedException(nameof(FoliwarpRenderer));
        const int limit = 15 * 1024 * 1024;
        // Every UTF-16 code unit needs at least one UTF-8 byte. Bound the
        // byte count before allocating, then encode into that exact buffer.
        int length = html.Length > limit ? html.Length : Utf8.GetByteCount(html);
        if (length > limit)
            throw new ArgumentException("HTML exceeds 15 MiB", nameof(html));
#if !NETFRAMEWORK
        // Reuse small input buffers without retaining multi-megabyte templates.
        if (length <= 128 * 1024)
        {
            byte[] input = ArrayPool<byte>.Shared.Rent(length);
            try { return EncodeAndRender(html, input, pagedJs, out result, write, dpi); }
            finally { ArrayPool<byte>.Shared.Return(input, clearArray: true); }
        }
#endif
        return EncodeAndRender(html, Allocate(length), pagedJs, out result, write, dpi);
    }

    private int EncodeAndRender(string html, byte[] input, bool pagedJs, out NativeBuffer result, WriteCallback? write,
        float? dpi)
    {
        // The rented capacity can exceed the number of bytes we encoded.
        int written = Utf8.GetBytes(html, 0, html.Length, input, 0);
        // Images: one file per page for a callback, otherwise one file for all.
        if (dpi is float resolution)
            return write is not null
                ? fw_render_images(handle, input, (nuint)written, pagedJs ? 1 : 0, resolution, write, IntPtr.Zero, out result)
                : fw_render_image(handle, input, (nuint)written, pagedJs ? 1 : 0, resolution, out result);
        if (write is not null)
            return fw_render_to(handle, input, (nuint)written, pagedJs ? 1 : 0, write, IntPtr.Zero, out result);
        return pagedJs
            ? fw_render_paged_js(handle, input, (nuint)written, out result)
            : fw_render(handle, input, (nuint)written, out result);
    }

#if !NETFRAMEWORK
    /// <summary>Write native PDF batches using the destination’s asynchronous API.</summary>
    /// <remarks>Rendering is synchronous. Cancellation can prevent rendering or stop delivery,
    /// with checks between native output batches. A failed write can leave a partial PDF.
    /// The caller remains responsible for flushing and closing the destination.</remarks>
    public Task RenderToAsync(string html, Stream destination, CancellationToken cancellationToken = default)
        => WritePdfAsync(html, destination, false, cancellationToken);

    /// <summary>Like RenderToAsync, using Paged.js CSS conventions without running scripts.</summary>
    public Task RenderPagedJsToAsync(string html, Stream destination, CancellationToken cancellationToken = default)
        => WritePdfAsync(html, destination, true, cancellationToken);

    private async Task WritePdfAsync(string html, Stream destination, bool pagedJs, CancellationToken token)
    {
        ValidateDestination(destination);
        token.ThrowIfCancellationRequested();
        var writer = AsyncOutput.Rent(destination, token);
        try
        {
            int status = RenderNative(html, pagedJs, out var result, writer.Callback);
            try
            {
                writer.Failure?.Throw();
                if (status != 0) throw NativeError(result);
            }
            finally { fw_buffer_free(result); }
        }
        catch
        {
            // A callback or native error can follow an incomplete write.
            // Never return its storage to the pool while the stream owns it.
            await writer.FinishAsync(discard: true).ConfigureAwait(false);
            throw;
        }
        await writer.FinishAsync(discard: false).ConfigureAwait(false);
    }

    // Native slices are valid only until the callback returns. A synchronous
    // completion reuses one rental. If the destination suspends, preserve only
    // the unconsumed suffix and never block the native thread on async I/O.
    private sealed class AsyncOutput
    {
        // Reuse the native callback thunk on a warm thread. Reentrant calls
        // and suspended writers cannot see an in-use instance.
        [ThreadStatic] private static AsyncOutput? spare;
        internal readonly WriteCallback Callback;
        private Stream destination = Stream.Null;
        private CancellationToken token;

        private AsyncOutput() => Callback = Accept;

        internal static AsyncOutput Rent(Stream destination, CancellationToken token)
        {
            var output = spare ?? new AsyncOutput();
            spare = null;
            output.destination = destination;
            output.token = token;
            return output;
        }

        private byte[]? active;
        private ValueTask pending;
        private Queue<(byte[] Data, int Count)>? backlog;
        internal ExceptionDispatchInfo? Failure { get; private set; }

        private int Accept(IntPtr context, IntPtr data, nuint size)
        {
            try
            {
                int length = checked((int)size);
                for (int offset = 0; offset < length;)
                {
                    token.ThrowIfCancellationRequested();
                    int count = Math.Min(length - offset, ChunkSize);
                    if (DrainCompleted())
                    {
                        if (active is null || active.Length < count)
                        {
                            ReturnActive();
                            active = ArrayPool<byte>.Shared.Rent(count);
                        }
                        Marshal.Copy(IntPtr.Add(data, offset), active, 0, count);
                        pending = destination.WriteAsync(active.AsMemory(0, count), token);
                    }
                    else
                    {
                        backlog ??= new();
                        byte[] copy = ArrayPool<byte>.Shared.Rent(count);
                        try
                        {
                            Marshal.Copy(IntPtr.Add(data, offset), copy, 0, count);
                            backlog.Enqueue((copy, count));
                        }
                        catch
                        {
                            ArrayPool<byte>.Shared.Return(copy, clearArray: true);
                            throw;
                        }
                    }
                    offset += count;
                }
                return 0;
            }
            catch (Exception ex)
            {
                Failure = ExceptionDispatchInfo.Capture(ex);
                return 1;
            }
        }

        // A ValueTask backed by an IValueTaskSource must be consumed exactly
        // once, including on fault. Clear it before propagating an error.
        private bool DrainCompleted()
        {
            while (pending.IsCompleted)
            {
                var completed = pending;
                pending = default;
                completed.GetAwaiter().GetResult();
                token.ThrowIfCancellationRequested();
                if (backlog is null || !backlog.TryDequeue(out var next)) return true;
                ReturnActive();
                active = next.Data;
                pending = destination.WriteAsync(active.AsMemory(0, next.Count), token);
            }
            return false;
        }

        internal async ValueTask FinishAsync(bool discard)
        {
            try
            {
                await pending.ConfigureAwait(false);
                while (!discard && backlog is not null && backlog.TryDequeue(out var next))
                {
                    ReturnActive();
                    active = next.Data;
                    token.ThrowIfCancellationRequested();
                    await destination.WriteAsync(active.AsMemory(0, next.Count), token).ConfigureAwait(false);
                }
            }
            finally
            {
                ReturnActive();
                while (backlog is not null && backlog.TryDequeue(out var item))
                    ArrayPool<byte>.Shared.Return(item.Data, clearArray: true);
                backlog = null;
                pending = default;
                Failure = null;
                destination = Stream.Null;
                token = default;
                spare = this;
            }
        }

        private void ReturnActive()
        {
            if (active is not null) ArrayPool<byte>.Shared.Return(active, clearArray: true);
            active = null;
        }
    }
#endif

    private static void ValidateDestination(Stream destination)
    {
        if (destination is null) throw new ArgumentNullException(nameof(destination));
        if (!destination.CanWrite)
            throw new ArgumentException("The destination must be writable.", nameof(destination));
    }

    private void WritePdf(string html, Stream destination, bool pagedJs)
    {
        ValidateDestination(destination);
        // Native code borrows the delegate only for this call. Never unwind
        // a managed exception through Rust or share state across renders.
        ExceptionDispatchInfo? failure = null;
        int Write(IntPtr context, IntPtr data, nuint size)
        {
            try
            {
                WriteBuffer(destination, data, checked((int)size));
                return 0;
            }
            catch (Exception ex)
            {
                failure = ExceptionDispatchInfo.Capture(ex);
                return 1;
            }
        }

        int status = RenderNative(html, pagedJs, out var result, Write);
        try
        {
            failure?.Throw();
            if (status != 0) throw NativeError(result);
        }
        finally { fw_buffer_free(result); }
    }

    // Bound the copy even for streams whose span overload rents an array.
    private const int ChunkSize = 64 * 1024;

#if NETFRAMEWORK
    [ThreadStatic] private static byte[]? spare;

    private static void WriteBuffer(Stream destination, IntPtr data, int length)
    {
        // Stream.Write can re-enter the renderer. Check out this thread's
        // scratch array exclusively, and clear document data before reuse.
        byte[] chunk = spare ?? new byte[ChunkSize];
        spare = null;
        try
        {
            for (int offset = 0; offset < length;)
            {
                int count = Math.Min(ChunkSize, length - offset);
                Marshal.Copy(IntPtr.Add(data, offset), chunk, 0, count);
                destination.Write(chunk, 0, count);
                offset += count;
            }
        }
        finally
        {
            Array.Clear(chunk, 0, chunk.Length);
            spare = chunk;
        }
    }
#else
    private static unsafe void WriteBuffer(Stream destination, IntPtr data, int length)
    {
        // The native buffer is owned by this call until the final synchronous
        // Write returns or throws. No native memory escapes to the caller.
        var bytes = new ReadOnlySpan<byte>(data.ToPointer(), length);
        while (!bytes.IsEmpty)
        {
            int count = Math.Min(bytes.Length, ChunkSize);
            destination.Write(bytes[..count]);
            bytes = bytes[count..];
        }
    }
#endif

    private static byte[] Allocate(int length)
    {
#if NETFRAMEWORK
        return new byte[length];
#else
        return GC.AllocateUninitializedArray<byte>(length);
#endif
    }

    private static byte[] CopyAndFree(int status, NativeBuffer result)
    {
        try
        {
            if (status != 0) throw NativeError(result);
            return Copy(result);
        }
        finally { fw_buffer_free(result); }
    }

    private static InvalidOperationException NativeError(NativeBuffer result) =>
        new(Encoding.UTF8.GetString(Copy(result)));

    private static byte[] Copy(NativeBuffer result)
    {
        int length = checked((int)result.Length);
        byte[] bytes = Allocate(length);
        if (length > 0) Marshal.Copy(result.Data, bytes, 0, length);
        return bytes;
    }

    public void Dispose() => handle.Dispose();
}
