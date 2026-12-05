# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

# Offline help checks for the Windows installer tests.

function Read-CliHelp([string] $Executable, [string] $WorkingDirectory) {
    $start = [System.Diagnostics.ProcessStartInfo]::new($Executable)
    $start.UseShellExecute = $false
    $start.WorkingDirectory = $WorkingDirectory
    $start.RedirectStandardOutput = $true
    $start.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $start.ArgumentList.Add('--help')
    $cli = [System.Diagnostics.Process]::Start($start)
    try {
        $output = $cli.StandardOutput.ReadToEndAsync()
        if (-not $cli.WaitForExit(10000)) {
            $cli.Kill()
            $cli.WaitForExit()
            Fail 'torrplay.exe --help did not exit'
        }
        if ($cli.ExitCode -ne 0) { Fail "torrplay.exe --help exited with $($cli.ExitCode)" }
        $output.GetAwaiter().GetResult() -split '\r?\n'
    } finally {
        $cli.Dispose()
    }
}

function Initialize-OfflineHelpInterop {
    if (-not ('TorrPlaySmoke.ShellLink' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
using System.Security;
using System.Security.Principal;
using System.Text;
using Microsoft.Win32.SafeHandles;

namespace TorrPlaySmoke
{
    [ComImport, Guid("000214F9-0000-0000-C000-000000000046")]
    [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    internal interface IShellLinkW
    {
        // Keep the intervening methods in native vtable order through SetPath.
        [PreserveSig]
        int GetPath([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder path,
                    int size, IntPtr findData, uint flags);
        void GetIDList(out IntPtr idList);
        void SetIDList(IntPtr idList);
        void GetDescription([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder description, int size);
        void SetDescription([MarshalAs(UnmanagedType.LPWStr)] string description);
        void GetWorkingDirectory([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder directory, int size);
        void SetWorkingDirectory([MarshalAs(UnmanagedType.LPWStr)] string directory);
        void GetArguments([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder arguments, int size);
        void SetArguments([MarshalAs(UnmanagedType.LPWStr)] string arguments);
        void GetHotkey(out short hotkey);
        void SetHotkey(short hotkey);
        void GetShowCmd(out int command);
        void SetShowCmd(int command);
        void GetIconLocation([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder icon, int size, out int index);
        void SetIconLocation([MarshalAs(UnmanagedType.LPWStr)] string icon, int index);
        void SetRelativePath([MarshalAs(UnmanagedType.LPWStr)] string path, uint reserved);
        void Resolve(IntPtr window, uint flags);
        void SetPath([MarshalAs(UnmanagedType.LPWStr)] string path);
    }

    [StructLayout(LayoutKind.Sequential)]
    internal struct PropertyKey
    {
        public Guid Format;
        public uint Id;
    }

    [StructLayout(LayoutKind.Sequential)]
    internal struct PropVariant
    {
        public ushort Type;
        private ushort reserved1, reserved2, reserved3;
        public IntPtr Value;
        private IntPtr unionPadding;
    }

    [ComImport, Guid("886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99")]
    [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    internal interface IPropertyStore
    {
        void GetCount(out uint count);
        void GetAt(uint index, out PropertyKey key);
        void GetValue(ref PropertyKey key, out PropVariant value);
    }

    public static class ShellLink
    {
        [DllImport("kernel32.dll")]
        public static extern ushort GetUserDefaultUILanguage();

        [DllImport("ole32.dll")]
        private static extern int PropVariantClear(ref PropVariant value);

        private static object Create()
        {
            return Activator.CreateInstance(Type.GetTypeFromCLSID(
                new Guid("00021401-0000-0000-C000-000000000046")));
        }

        private static string ReadAppUserModelId(object link)
        {
            var key = new PropertyKey { Format = new Guid("9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3"), Id = 5 };
            ((IPropertyStore)link).GetValue(ref key, out var value);
            try
            {
                return value.Type switch
                {
                    8 => Marshal.PtrToStringBSTR(value.Value), // VT_BSTR
                    31 => Marshal.PtrToStringUni(value.Value), // VT_LPWSTR
                    _ => ""
                };
            }
            finally
            {
                PropVariantClear(ref value);
            }
        }

        public static string[] Read(string path, bool readAppUserModelId)
        {
            const uint rawPath = 4;
            var link = Create();
            try
            {
                ((IPersistFile)link).Load(path, 0);
                var target = new StringBuilder(32768);
                var arguments = new StringBuilder(32768);
                var icon = new StringBuilder(32768);
                var shortcut = (IShellLinkW)link;
                int result = shortcut.GetPath(target, target.Capacity, IntPtr.Zero, rawPath);
                Marshal.ThrowExceptionForHR(result);
                shortcut.GetArguments(arguments, arguments.Capacity);
                shortcut.GetIconLocation(icon, icon.Capacity, out int iconIndex);
                return new[] { target.ToString(), arguments.ToString(), icon.ToString(), iconIndex.ToString(),
                    readAppUserModelId ? ReadAppUserModelId(link) : "" };
            }
            finally
            {
                Marshal.FinalReleaseComObject(link);
            }
        }

        public static void Write(string path, string target)
        {
            var link = Create();
            try
            {
                ((IShellLinkW)link).SetPath(target);
                ((IPersistFile)link).Save(path, true);
            }
            finally
            {
                Marshal.FinalReleaseComObject(link);
            }
        }
    }

    public static class StandardUserHelp
    {
        [DllImport("advapi32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        private static extern bool LogonUserW(string user, string domain, IntPtr password,
            int logonType, int provider, out SafeAccessTokenHandle token);

        public static void CheckFiles(string user, string domain, SecureString password,
            string expectedSid, string shortcut, string helpFile)
        {
            const int interactiveLogon = 2;
            const int defaultProvider = 0;
            SafeAccessTokenHandle token;
            IntPtr secret = Marshal.SecureStringToGlobalAllocUnicode(password);
            try
            {
                if (!LogonUserW(user, domain, secret, interactiveLogon, defaultProvider, out token))
                {
                    int error = Marshal.GetLastWin32Error();
                    token?.Dispose();
                    throw new Win32Exception(error);
                }
            }
            finally
            {
                Marshal.ZeroFreeGlobalAllocUnicode(secret);
            }

            using (token)
            {
                WindowsIdentity.RunImpersonated(token, () =>
                {
                    using var identity = WindowsIdentity.GetCurrent();
                    if (identity.User?.Value != expectedSid ||
                        new WindowsPrincipal(identity).IsInRole(WindowsBuiltInRole.Administrator))
                    {
                        throw new InvalidOperationException("The help check must run as the standard test user.");
                    }

                    foreach (string path in new[] { shortcut, helpFile })
                    {
                        using var stream = File.OpenRead(path);
                        if (stream.ReadByte() < 0)
                        {
                            throw new IOException($"The installed file is empty at {path}.");
                        }
                    }
                });
            }
        }
    }
}
'@
    }
}

function Assert-ShortcutTarget([string] $Path, [string] $HelpFile, [string] $ExpectedArguments = '',
    [string] $ExpectedIcon = '', [string] $ExpectedAppUserModelId = '') {
    Initialize-OfflineHelpInterop
    $target, $arguments, $icon, $index, $appUserModelId = [TorrPlaySmoke.ShellLink]::Read(
        $Path, ($ExpectedAppUserModelId -ne ''))
    if ($target -ne $HelpFile -or $arguments -ne $ExpectedArguments) {
        Fail "expected Help shortcut target '$HelpFile' with arguments '$ExpectedArguments', got '$target' with arguments '$arguments'"
    }
    if ($ExpectedAppUserModelId -and $appUserModelId -cne $ExpectedAppUserModelId) {
        Fail "expected AppUserModelID '$ExpectedAppUserModelId' for '$Path', got '$appUserModelId'"
    }
    if ($ExpectedIcon -and ($index -ne '0' -or -not $icon -or
            -not (Test-Path -LiteralPath $icon -PathType Leaf) -or
            (Get-FileHash -LiteralPath $icon).Hash -ne (Get-FileHash -LiteralPath $ExpectedIcon).Hash)) {
        Fail "expected the open-book icon for '$Path', got '$icon' at index '$index'"
    }
}
