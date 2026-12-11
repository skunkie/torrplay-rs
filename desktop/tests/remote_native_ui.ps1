# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

param([int]$ProcessId, [string]$Action, [string]$Value, [string]$OwnerTitle)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, WindowsBase
$root = [Windows.Automation.AutomationElement]::RootElement
$desc = [Windows.Automation.TreeScope]::Descendants
$deadline = [DateTime]::UtcNow.AddSeconds(25)

function Find-Control($Parent, $Property, $Expected) {
    if ($null -eq $Parent) { return }
    $condition = [Windows.Automation.PropertyCondition]::new($Property, $Expected)
    return $Parent.FindFirst($desc, $condition)
}
function Find-ByName($Parent, $Name) {
    Find-Control $Parent ([Windows.Automation.AutomationElement]::NameProperty) $Name
}
function Find-ByType($Parent, $ControlType) {
    Find-Control $Parent ([Windows.Automation.AutomationElement]::ControlTypeProperty) $ControlType
}
function Wait-Control([string]$Description, [scriptblock]$Find) {
    do {
        try {
            $control = & $Find
            if ($null -ne $control) { return $control }
        } catch [Windows.Automation.ElementNotAvailableException] {
            # The Connect form replaces its document after submission.
        }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "No automation control for $Action ($Description)"
}
function Invoke-Control($Control) {
    $Control.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
}
$top = [Windows.Automation.TreeScope]::Children
$process = [Windows.Automation.PropertyCondition]::new(
    [Windows.Automation.AutomationElement]::ProcessIdProperty, $ProcessId
)
if ($Action -like 'connect-*' -or $Action -in 'approval-edit', 'storage-observation') {
    # Owned windows can be nested below their owner in the automation tree.
    # Start from the native window and use UI Automation for its WebView.
    Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class ConnectDialog {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string cls, string title);
    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr hwnd);
    public static IntPtr Find(uint processId, string title) {
        var hwnd = IntPtr.Zero;
        while ((hwnd = FindWindowEx(IntPtr.Zero, hwnd, null, title)) != IntPtr.Zero) {
            uint pid;
            GetWindowThreadProcessId(hwnd, out pid);
            if (pid == processId && IsWindowVisible(hwnd)) return hwnd;
        }
        return IntPtr.Zero;
    }
}
'@
}
function Find-ConnectDialog([string]$Title = ('Connect to Server' + [char]0x2026)) {
    $handle = [ConnectDialog]::Find($ProcessId, $Title)
    if ($handle -ne [IntPtr]::Zero) {
        return [Windows.Automation.AutomationElement]::FromHandle($handle)
    }
}

if ($Action -eq 'connect-exists') {
    if ($null -ne (Find-ConnectDialog)) { Write-Output 'open' }
    return
}
if ($Action -like 'connect-*' -and $Action -ne 'connect-open') {
    Add-Type -AssemblyName System.Windows.Forms
    $dialog = Wait-Control 'Connect to Server dialog' { Find-ConnectDialog }
    $editType = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::ControlTypeProperty,
        [Windows.Automation.ControlType]::Edit
    )
    switch ($Action) {
        'connect-click' {
            $button = Wait-Control $Value { Find-ByName (Find-ConnectDialog) $Value }
            Invoke-Control $button
        }
        'connect-select' {
            $list = Wait-Control 'saved servers' {
                Find-ByType (Find-ConnectDialog) ([Windows.Automation.ControlType]::ComboBox)
            }
            $list.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
            $item = Wait-Control $Value {
                $visibleDialog = Find-ConnectDialog
                if ($visibleDialog) {
                    $option = Find-ByName $visibleDialog $Value
                    if ($option -and !$option.Current.IsOffscreen) { return $option }
                }
                Find-ByName $root $Value
            }
            $selection = $null
            if ($item.TryGetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern, [ref]$selection)) {
                $selection.Select()
            } else {
                Invoke-Control $item
            }
        }
        { $_ -in 'connect-saved-state', 'connect-recent-state' } {
            $null = Wait-Control "saved server selection $Value" {
                $visibleDialog = Find-ConnectDialog
                $remove = Find-ByName $visibleDialog 'Remove saved server'
                if (!$remove -or $remove.Current.IsEnabled -ne ($Action -eq 'connect-saved-state')) { return }
                $list = Find-ByType $visibleDialog ([Windows.Automation.ControlType]::ComboBox)
                if (!$list) { return }
                $selection = $null
                if ($list.TryGetCurrentPattern([Windows.Automation.SelectionPattern]::Pattern, [ref]$selection)) {
                    if ($selection.Current.GetSelection().Current.Name -contains $Value) { return $list }
                }
                $current = $null
                if ($list.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$current)) {
                    if ($current.Current.Value -eq $Value) { return $list }
                }
            }
        }
        'connect-approval-cleared' {
            $null = Wait-Control 'cleared HTTP approval message' {
                $dialog = Find-ConnectDialog
                if ($dialog -and !(Find-ByName $dialog 'Allow the unencrypted connection to use this address.')) {
                    return $dialog
                }
            }
        }
        'connect-approval-status' {
            $null = Wait-Control 'LAN HTTP approval message' {
                Find-ByName (Find-ConnectDialog) 'Allow the unencrypted connection to use this address.'
            }
        }
        { $_ -in 'connect-check-http', 'connect-checked-http', 'connect-unchecked-http' } {
            $checkBox = Wait-Control 'LAN HTTP approval checkbox' {
                $control = Find-ByType (Find-ConnectDialog) ([Windows.Automation.ControlType]::CheckBox)
                if ($control -and !$control.Current.IsOffscreen) { return $control }
            }
            $toggle = $checkBox.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern)
            $expected = [Windows.Automation.ToggleState]::Off
            if ($Action -eq 'connect-checked-http') { $expected = [Windows.Automation.ToggleState]::On }
            if ($toggle.Current.ToggleState -ne $expected) {
                throw 'Unexpected LAN HTTP approval checkbox state'
            }
            if ($Action -eq 'connect-check-http') { $toggle.Toggle() }
        }
        { $_ -in 'connect-address', 'connect-fill-address', 'connect-edit-address', 'connect-edit-name', 'connect-enter' } {
            $field = Wait-Control 'server address and display name' {
                $visibleDialog = Find-ConnectDialog
                if (!$visibleDialog) { return }
                $fields = $visibleDialog.FindAll($desc, $editType)
                if ($fields.Count -ge 2) {
                    if ($Action -eq 'connect-address') {
                        return $fields[0].GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current.Value
                    }
                    if ($Action -eq 'connect-edit-name') { return $fields[1] }
                    return $fields[0]
                }
            }
            if ($Action -eq 'connect-address') {
                Write-Output $field
            } else {
                $field.SetFocus()
                if ($Action -eq 'connect-enter') {
                    [Windows.Forms.SendKeys]::SendWait('{ENTER}')
                } elseif ($Action -in 'connect-fill-address', 'connect-edit-name') {
                    # Set the exact name without routing individual keys through the foreground window.
                    $pattern = $field.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern)
                    $pattern.SetValue($Value)
                    $null = Wait-Control 'updated field value' {
                        if ($pattern.Current.Value -ceq $Value) { return $true }
                    }
                } else {
                    [Windows.Forms.SendKeys]::SendWait('^a')
                    [Windows.Forms.SendKeys]::SendWait($Value)
                }
            }
        }
        default { throw "Unknown Connect dialog action $Action" }
    }
    return
}

$owner = Wait-Control 'remote window' {
    if ($OwnerTitle -and $Action -in 'approval-edit', 'storage-observation') {
        return Find-ConnectDialog $OwnerTitle
    }
    foreach ($candidate in $root.FindAll($top, $process)) {
        if ($OwnerTitle) {
            if ($candidate.Current.Name -eq $OwnerTitle) { return $candidate }
        } elseif ($candidate.Current.Name -like (([string][char]0x26a0) + ' http://*')) {
            return $candidate
        }
    }
}
if ($Action -eq 'switch-language') {
    $button = Wait-Control 'language switch in the local page' { Find-ByName $owner 'Switch language' }
    Invoke-Control $button
    return
}
if ($Action -in 'connect-open', 'menu-help') {
    Add-Type @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class NativeMenu {
    [StructLayout(LayoutKind.Sequential)]
    private struct Point { public int X, Y; }
    [StructLayout(LayoutKind.Sequential)]
    private struct Rect { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)]
    private struct GuiThreadInfo {
        public int Size, Flags;
        public IntPtr Active, Focus, Capture, MenuOwner, MoveSize, Caret;
        public Rect CaretRect;
    }
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string cls, string name);
    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")]
    private static extern bool GetGUIThreadInfo(uint id, ref GuiThreadInfo info);
    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr hwnd, IntPtr processId);
    [DllImport("user32.dll")]
    private static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")]
    private static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetWindowPos(IntPtr hwnd, IntPtr after, int x, int y, int cx, int cy, uint flags);
    [DllImport("user32.dll")]
    private static extern IntPtr WindowFromPhysicalPoint(Point point);
    [DllImport("user32.dll")]
    private static extern IntPtr GetAncestor(IntPtr hwnd, uint flags);
    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool SetPhysicalCursorPos(int x, int y);
    [DllImport("user32.dll")]
    private static extern void mouse_event(uint flags, uint x, uint y, uint data, UIntPtr extra);
    [DllImport("user32.dll")]
    private static extern IntPtr GetMenu(IntPtr hwnd);
    [DllImport("user32.dll")]
    private static extern bool GetMenuItemRect(IntPtr hwnd, IntPtr menu, uint index, out Rect rect);
    public static bool ClickItem(IntPtr owner, uint index) {
        Rect bounds;
        if (!GetMenuItemRect(owner, GetMenu(owner), index, out bounds)) return false;
        int x = (bounds.Left + bounds.Right) / 2, y = (bounds.Top + bounds.Bottom) / 2;
        if (WindowFromPhysicalPoint(new Point { X = x, Y = y }) != owner) return false;
        Click(owner, x, y);
        return true;
    }
    public static IntPtr FindPopup(IntPtr owner) {
        const int GUI_INMENUMODE = 4;
        var thread = GetWindowThreadProcessId(owner, IntPtr.Zero);
        var info = new GuiThreadInfo { Size = Marshal.SizeOf(typeof(GuiThreadInfo)) };
        if (thread == 0 || GetForegroundWindow() != owner || !GetGUIThreadInfo(thread, ref info)
            || (info.Flags & GUI_INMENUMODE) == 0 || info.MenuOwner != owner) return IntPtr.Zero;
        // #32768 is the Win32 popup menu window class.
        var popup = IntPtr.Zero;
        while ((popup = FindWindowEx(IntPtr.Zero, popup, "#32768", null)) != IntPtr.Zero) {
            if (GetWindowThreadProcessId(popup, IntPtr.Zero) == thread && IsWindowVisible(popup))
                return popup;
        }
        return IntPtr.Zero;
    }
    public static void Raise(IntPtr owner) {
        // HWND_TOP without moving, resizing or activating the window.
        if (!SetWindowPos(owner, IntPtr.Zero, 0, 0, 0, 0, 0x0013)) throw new Win32Exception();
        SetForegroundWindow(owner);
    }
    public static void Click(IntPtr owner, int x, int y) {
        if (GetAncestor(WindowFromPhysicalPoint(new Point { X = x, Y = y }), 2) != owner)
            throw new InvalidOperationException("The click target is obscured");
        if (!SetPhysicalCursorPos(x, y)) throw new Win32Exception();
        mouse_event(2, 0, 0, 0, UIntPtr.Zero);
        mouse_event(4, 0, 0, 0, UIntPtr.Zero);
    }
}
'@
    $ownerHandle = [IntPtr]$owner.Current.NativeWindowHandle
    [NativeMenu]::Raise($ownerHandle)
    if ($Action -eq 'menu-help') {
        function Find-HelpProcess {
            Get-CimInstance Win32_Process -Filter "ParentProcessId = $ProcessId AND Name = 'torrplay-desktop.exe'" |
                Where-Object { $_.CommandLine -match '\s--offline-help$' }
        }
        try {
            $null = Wait-Control 'native Help menu' {
                if ([NativeMenu]::ClickItem($ownerHandle, 1)) { return $true }
            }
            $viewer = Wait-Control 'the separate offline Help viewer with its loaded guide' {
                foreach ($child in (Find-HelpProcess)) {
                    $viewerProcess = [Windows.Automation.PropertyCondition]::new(
                        [Windows.Automation.AutomationElement]::ProcessIdProperty, [int]$child.ProcessId
                    )
                    foreach ($candidate in $root.FindAll($top, $viewerProcess)) {
                        if (!$candidate.Current.IsOffscreen -and
                            (Find-ByName $candidate 'TorrPlay offline Help smoke guide')) { return $candidate }
                    }
                }
            }
            $viewerProcessId = $viewer.Current.ProcessId
            $viewer.GetCurrentPattern([Windows.Automation.WindowPattern]::Pattern).Close()
            $processToWait = Get-Process -Id $viewerProcessId -ErrorAction SilentlyContinue
            if ($processToWait -and !$processToWait.WaitForExit(5000)) {
                throw 'The offline Help viewer did not exit after closing'
            }
        } finally {
            Find-HelpProcess | ForEach-Object {
                Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
            }
        }
        Write-Output "Verified that Help opened the offline guide from $OwnerTitle."
    } else {
        $null = Wait-Control 'native File menu' {
            if ([NativeMenu]::ClickItem($ownerHandle, 0)) { return $true }
        }
        $popup = Wait-Control 'native connection menu' {
            $handle = [NativeMenu]::FindPopup($ownerHandle)
            if ($handle -ne [IntPtr]::Zero) { return $handle }
        }
        # The local menu has exactly one item. Target its visible popup directly,
        # without sending keys to whichever WebView happens to have focus.
        $bounds = [Windows.Automation.AutomationElement]::FromHandle($popup).Current.BoundingRectangle
        [NativeMenu]::Click($popup, [int]($bounds.X + $bounds.Width / 2),
            [int]($bounds.Y + $bounds.Height / 2))
        $null = Wait-Control 'connection menu to dismiss after selection' {
            if ([NativeMenu]::FindPopup($ownerHandle) -eq [IntPtr]::Zero) { return $true }
        }
        $null = Wait-Control 'Connect to Server dialog' { Find-ConnectDialog }
    }
    return
}
if ($Action -eq 'approval-edit') {
    $button = Wait-Control 'approval prompt' { Find-ByName $owner $Value }
    Invoke-Control $button
    return
}
if ($Action -eq 'page-play-state') {
    $button = Find-ByName $owner 'Play in TorrPlayer'
    if ($button -and $button.Current.IsEnabled -and !$button.Current.IsOffscreen) {
        Write-Output 'enabled'
    }
    return
}
if ($Action -eq 'page-play') {
    $button = Wait-Control 'in-page Play button' {
        $control = Find-ByName $owner 'Play in TorrPlayer'
        if ($control -and $control.Current.IsEnabled -and !$control.Current.IsOffscreen) { return $control }
    }
    Invoke-Control $button
    return
}
if ($Action -eq 'storage-observation') {
    [void](Wait-Control 'browser storage observation' { Find-ByName $owner $Value })
    return
}
if ($Action -eq 'local-player-play') {
    Add-Type -AssemblyName System.Windows.Forms
    $button = Wait-Control 'local Play button' { Find-ByName $owner 'Play in TorrPlayer' }
    $button.SetFocus()
    [Windows.Forms.SendKeys]::SendWait('{ENTER}')
    return
}
if ($Action -in 'dismiss-warning', 'find-warning', 'find-load-error', 'retry-load', 'edit-load') {
    if (!$OwnerTitle) { throw 'The remote window title is required to inspect its warning.' }
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class RemoteWarningDialog {
    [DllImport("user32.dll")]
    public static extern IntPtr GetWindow(IntPtr window, uint relation);

    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool PostMessageW(IntPtr window, uint message, IntPtr parameter, IntPtr data);
}
'@

    $ownerHandle = [IntPtr]$owner.Current.NativeWindowHandle
    if ($ownerHandle -eq [IntPtr]::Zero) { throw 'Could not resolve the remote window handle.' }
    $dialogTitle = if ($Action -in 'find-load-error', 'retry-load', 'edit-load') {
        $OwnerTitle -replace '^\u26a0 ', '' -replace ' \(Unencrypted connection\)$', ''
    } else { 'TorrPlayer' }
    $title = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::NameProperty, $dialogTitle)
    $text = [Windows.Automation.PropertyCondition]::new(
        [Windows.Automation.AutomationElement]::ControlTypeProperty,
        [Windows.Automation.ControlType]::Text
    )
    function Find-Warning {
        # TaskDialogIndirect creates an owned top-level HWND. UI Automation
        # can expose it at the desktop root or under the owner.
        $candidates = @($root.FindAll($top, $process)) + @($owner.FindAll($desc, $title))
        foreach ($candidate in $candidates) {
            try {
                if ($candidate.Current.Name -ne $dialogTitle) { continue }
                $window = [IntPtr]$candidate.Current.NativeWindowHandle
                if ($window -eq [IntPtr]::Zero -or [RemoteWarningDialog]::GetWindow($window, 4) -ne $ownerHandle) {
                    continue # GW_OWNER
                }
                foreach ($label in $candidate.FindAll($desc, $text)) {
                    if ($label.Current.Name.Contains($Value)) { return $candidate }
                }
            } catch [Windows.Automation.ElementNotAvailableException] {
                continue
            }
        }
    }

    if ($Action -in 'dismiss-warning', 'retry-load', 'edit-load') {
        $dialog = Wait-Control 'owned task dialog' { Find-Warning }
        $window = [IntPtr]$dialog.Current.NativeWindowHandle
        # rfd uses IDOK for a system OK button and ID_CUSTOM_YES/NO for Retry/Edit.
        $buttonId = if ($Action -eq 'retry-load') { 1004 } elseif ($Action -eq 'edit-load') { 1008 } else { 1 }
        if (![RemoteWarningDialog]::PostMessageW($window, 1126, [IntPtr]$buttonId, [IntPtr]::Zero)) {
            throw "Could not activate the button in the owned task dialog ($Action)"
        }
    } elseif ($null -ne (Find-Warning)) {
        Write-Output $Value
    }
    return
}

throw "Unknown native smoke action $Action"
