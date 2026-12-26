using Microsoft.Win32.SafeHandles;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;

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
    private static extern void fw_buffer_free(NativeBuffer result);

    [DllImport(Library, CallingConvention = CallingConvention.Cdecl)]
    private static extern void fw_destroy(IntPtr renderer);

    /// <summary>Load local fonts once. The renderer can serve concurrent calls.</summary>
    public FoliwarpRenderer(params string[] fontPaths)
    {
        ArgumentNullException.ThrowIfNull(fontPaths);
        if (!OperatingSystem.IsMacOS() || RuntimeInformation.ProcessArchitecture != Architecture.Arm64)
            throw new PlatformNotSupportedException("This Foliwarp preview supports macOS arm64.");
        if (fw_abi_version() != 1)
            throw new InvalidOperationException("Unsupported Foliwarp native ABI.");
        byte[] paths = JsonSerializer.SerializeToUtf8Bytes(fontPaths);
        int status = fw_create(paths, (nuint)paths.Length, out var pointer, out var result);
        handle.Initialize(pointer);
        CopyAndFree(status, result);
    }

    /// <summary>Return a managed PDF byte array. Input is limited to 15 MiB of UTF-8.</summary>
    public byte[] Render(string html)
    {
        ArgumentNullException.ThrowIfNull(html);
        ObjectDisposedException.ThrowIf(handle.IsClosed, this);
        if (Utf8.GetByteCount(html) > 15 * 1024 * 1024)
            throw new ArgumentException("HTML exceeds 15 MiB", nameof(html));
        byte[] input = Utf8.GetBytes(html);
        int status = fw_render(handle, input, (nuint)input.Length, out var result);
        return CopyAndFree(status, result);
    }

    private static byte[] CopyAndFree(int status, NativeBuffer result)
    {
        try
        {
            int length = checked((int)result.Length);
            byte[] bytes = GC.AllocateUninitializedArray<byte>(length);
            if (length > 0) Marshal.Copy(result.Data, bytes, 0, length);
            if (status != 0) throw new InvalidOperationException(Encoding.UTF8.GetString(bytes));
            return bytes;
        }
        finally { fw_buffer_free(result); }
    }

    public void Dispose() => handle.Dispose();
}
