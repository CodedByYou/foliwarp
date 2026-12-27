using Microsoft.Win32.SafeHandles;
using System.Runtime.InteropServices;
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
        if (!(OperatingSystem.IsMacOS() && RuntimeInformation.ProcessArchitecture == Architecture.Arm64) &&
            !(OperatingSystem.IsWindows() && RuntimeInformation.ProcessArchitecture == Architecture.X64))
            throw new PlatformNotSupportedException("Foliwarp requires macOS arm64 or Windows x64.");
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

    /// <summary>Write the completed PDF synchronously, leaving the stream open and unflushed.</summary>
    /// <remarks>Rendering finishes before the first write. A write failure can leave partial output.</remarks>
    public void RenderTo(string html, Stream destination) => WritePdf(html, destination, false);

    /// <summary>Write the PDF using Paged.js CSS conventions. Scripts do not run.</summary>
    /// <remarks>Like RenderTo, this leaves the stream open and propagates write failures.</remarks>
    public void RenderPagedJsTo(string html, Stream destination) => WritePdf(html, destination, true);

    private byte[] RenderCore(string html, bool pagedJs)
    {
        int status = RenderNative(html, pagedJs, out var result);
        return CopyAndFree(status, result);
    }

    private int RenderNative(string html, bool pagedJs, out NativeBuffer result)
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
            try { return EncodeAndRender(html, input, pagedJs, out result); }
            finally { ArrayPool<byte>.Shared.Return(input, clearArray: true); }
        }
#endif
        return EncodeAndRender(html, Allocate(length), pagedJs, out result);
    }

    private int EncodeAndRender(string html, byte[] input, bool pagedJs, out NativeBuffer result)
    {
        // The rented capacity can exceed the number of bytes we encoded.
        int written = Utf8.GetBytes(html, 0, html.Length, input, 0);
        return pagedJs
            ? fw_render_paged_js(handle, input, (nuint)written, out result)
            : fw_render(handle, input, (nuint)written, out result);
    }

#if !NETFRAMEWORK
    /// <summary>Render the complete PDF, then write it asynchronously to the caller's stream.</summary>
    /// <remarks>Rendering is synchronous. Cancellation can prevent rendering or stop delivery,
    /// but cannot interrupt the native call. A failed write can leave a partial PDF.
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
        int status = RenderNative(html, pagedJs, out var result);
        byte[]? chunk = null;
        try
        {
            if (status != 0) throw NativeError(result);
            int length = checked((int)result.Length);
            // An await can switch threads. Keep the rental exclusive until WriteAsync finishes.
            chunk = ArrayPool<byte>.Shared.Rent(Math.Min(length, ChunkSize));
            for (int offset = 0; offset < length;)
            {
                token.ThrowIfCancellationRequested();
                int count = Math.Min(length - offset, ChunkSize);
                Marshal.Copy(IntPtr.Add(result.Data, offset), chunk, 0, count);
                await destination.WriteAsync(chunk.AsMemory(0, count), token).ConfigureAwait(false);
                offset += count;
            }
        }
        finally
        {
            fw_buffer_free(result);
            if (chunk is not null) ArrayPool<byte>.Shared.Return(chunk, clearArray: true);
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
        int status = RenderNative(html, pagedJs, out var result);
        try
        {
            if (status != 0) throw NativeError(result);
            WriteBuffer(destination, result.Data, checked((int)result.Length));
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
