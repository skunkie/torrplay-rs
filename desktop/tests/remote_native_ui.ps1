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
function Find-ConnectDialog {
    $title = 'Connect to Server' + [char]0x2026
    foreach ($candidate in $root.FindAll($top, $process)) {
        try {
            if ($candidate.Current.Name -eq $title) { return $candidate }
        } catch [Windows.Automation.ElementNotAvailableException] {
            continue
        }
    }
}

if ($Action -eq 'connect-exists') {
    if ($null -ne (Find-ConnectDialog)) { Write-Output 'open' }
    return
}
if ($Action -like 'connect-*') {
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
        'connect-saved-state' {
            $null = Wait-Control "saved server selection $Value" {
                $visibleDialog = Find-ConnectDialog
                $remove = Find-ByName $visibleDialog 'Remove saved server'
                if (!$remove -or !$remove.Current.IsEnabled) { return }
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
        { $_ -in 'connect-address', 'connect-edit-address', 'connect-edit-name', 'connect-enter' } {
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
    foreach ($candidate in $root.FindAll($top, $process)) {
        if ($OwnerTitle) {
            if ($candidate.Current.Name -eq $OwnerTitle) { return $candidate }
        } elseif ($candidate.Current.Name -like 'http://*') {
            return $candidate
        }
    }
}
function Find-Prompt($Name) {
    foreach ($candidate in $root.FindAll($top, $process)) {
        if ($candidate.Current.Name -eq $Name) { return $candidate }
    }
    Find-ByName $owner $Name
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
if ($Action -in 'dismiss-warning', 'find-warning', 'find-load-error', 'retry-load') {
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
    $dialogTitle = if ($Action -in 'find-load-error', 'retry-load') {
        $OwnerTitle -replace ' \(Unencrypted connection\)$', ''
    } else { 'Play in TorrPlayer' }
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

    if ($Action -in 'dismiss-warning', 'retry-load') {
        $dialog = Wait-Control 'owned task dialog' { Find-Warning }
        $window = [IntPtr]$dialog.Current.NativeWindowHandle
        # rfd uses IDOK for a system OK button and ID_CUSTOM_OK for Retry.
        $buttonId = if ($Action -eq 'retry-load') { 1000 } else { 1 }
        if (![RemoteWarningDialog]::PostMessageW($window, 1126, [IntPtr]$buttonId, [IntPtr]::Zero)) {
            throw "Could not activate the button in the owned task dialog ($Action)"
        }
    } elseif ($null -ne (Find-Warning)) {
        Write-Output $Value
    }
    return
}

switch ($Action) {
    { $_ -in 'sign-in-visible', 'cancel-sign-in' } {
        $cancel = Wait-Control 'sign-in cancel button' {
            Find-ByName (Find-Prompt 'Sign in to TorrPlay') 'Cancel'
        }
        if ($Action -eq 'cancel-sign-in') { Invoke-Control $cancel }
    }
    'password' {
        $dialog = Wait-Control 'sign-in dialog' { Find-Prompt 'Sign in to TorrPlay' }
        $edit = Wait-Control 'password input' { Find-ByType $dialog ([Windows.Automation.ControlType]::Edit) }
        $edit.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).SetValue($Value)
        Invoke-Control (Wait-Control 'continue button' { Find-ByName $dialog 'Continue' })
    }
    'profile' {
        $dialog = Wait-Control 'profile dialog' { Find-Prompt 'Play in TorrPlayer' }
        $combo = Wait-Control 'profile list' { Find-ByType $dialog ([Windows.Automation.ControlType]::ComboBox) }
        $combo.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
        $option = Wait-Control 'profile row' { Find-ByName $dialog $Value }
        $option.GetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern).Select()
        Invoke-Control (Wait-Control 'continue button' { Find-ByName $dialog 'Continue' })
    }
}
