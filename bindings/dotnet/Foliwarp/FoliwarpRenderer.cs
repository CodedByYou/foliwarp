using Microsoft.Win32.SafeHandles;
using System.Runtime.InteropServices;
using System.Text;
#if NETFRAMEWORK
using System.Runtime.Serialization.Json;
#else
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

    private byte[] RenderCore(string html, bool pagedJs)
    {
        if (html is null) throw new ArgumentNullException(nameof(html));
        if (handle.IsClosed) throw new ObjectDisposedException(nameof(FoliwarpRenderer));
        const int limit = 15 * 1024 * 1024;
        // Every UTF-16 code unit needs at least one UTF-8 byte. Bound the
        // byte count before allocating, then encode into that exact buffer.
        int length = html.Length > limit ? html.Length : Utf8.GetByteCount(html);
        if (length > limit)
            throw new ArgumentException("HTML exceeds 15 MiB", nameof(html));
        byte[] input = Allocate(length);
        Utf8.GetBytes(html, 0, html.Length, input, 0);
        NativeBuffer result;
        int status = pagedJs
            ? fw_render_paged_js(handle, input, (nuint)input.Length, out result)
            : fw_render(handle, input, (nuint)input.Length, out result);
        return CopyAndFree(status, result);
    }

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
            int length = checked((int)result.Length);
            byte[] bytes = Allocate(length);
            if (length > 0) Marshal.Copy(result.Data, bytes, 0, length);
            if (status != 0) throw new InvalidOperationException(Encoding.UTF8.GetString(bytes));
            return bytes;
        }
        finally { fw_buffer_free(result); }
    }

    public void Dispose() => handle.Dispose();
}
