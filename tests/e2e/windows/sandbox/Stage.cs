using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class LoadoutStage
{
    private const uint ReadAttributes = 0x80;
    private const uint ReadData = 0x80000000;
    private const uint OpenReparsePoint = 0x00200000;
    private const uint BackupSemantics = 0x02000000;
    private const uint DiskFile = 1;

    [StructLayout(LayoutKind.Sequential)]
    private struct Information
    {
        public uint Attributes;
        public System.Runtime.InteropServices.ComTypes.FILETIME CreationTime;
        public System.Runtime.InteropServices.ComTypes.FILETIME AccessTime;
        public System.Runtime.InteropServices.ComTypes.FILETIME WriteTime;
        public uint VolumeSerialNumber, SizeHigh, SizeLow, NumberOfLinks, FileIndexHigh, FileIndexLow;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern SafeFileHandle CreateFile(
        string path, uint access, FileShare share, IntPtr security, uint disposition,
        uint flags, IntPtr template);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetFileInformationByHandle(SafeFileHandle handle, out Information info);

    [DllImport("kernel32.dll")]
    private static extern uint GetFileType(SafeFileHandle handle);

    public static string Identity(SafeFileHandle handle)
    {
        Information info;
        if (!GetFileInformationByHandle(handle, out info))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "Cannot identify directory");
        return String.Format("{0:X8}:{1:X8}{2:X8}",
            info.VolumeSerialNumber, info.FileIndexHigh, info.FileIndexLow);
    }

    // Retain each component without delete sharing until the caller finishes copying its children.
    public static SafeFileHandle Open(string path, bool directory)
    {
        SafeFileHandle handle = CreateFile(path, directory ? ReadAttributes : ReadData,
            FileShare.Read, IntPtr.Zero, 3,
            OpenReparsePoint | BackupSemantics, IntPtr.Zero);
        try
        {
            if (handle.IsInvalid)
                throw new Win32Exception(Marshal.GetLastWin32Error(), "Cannot open " + path);
            Information info;
            if (!GetFileInformationByHandle(handle, out info))
                throw new Win32Exception(Marshal.GetLastWin32Error(), "Cannot inspect " + path);

            FileAttributes attrs = (FileAttributes)info.Attributes;
            if (GetFileType(handle) != DiskFile ||
                (attrs & (FileAttributes.ReparsePoint | FileAttributes.Device)) != 0 ||
                directory != ((attrs & FileAttributes.Directory) != 0))
                throw new IOException("Expected an ordinary " + (directory ? "directory: " : "file: ") + path);

            return handle;
        }
        catch
        {
            handle.Dispose();
            throw;
        }
    }
}
