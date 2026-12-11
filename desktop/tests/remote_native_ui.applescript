-- SPDX-FileCopyrightText: 2026 TorrPlay
--
-- SPDX-License-Identifier: MIT

on run arguments
    set appPid to item 1 of arguments as integer
    set taskName to item 2 of arguments
    set fieldValue to item 3 of arguments
    set ownerTitle to ""
    if (count of arguments) is greater than 3 then set ownerTitle to item 4 of arguments
    set lastError to "no accessibility elements returned"
    tell application "System Events"
        repeat 65 times
            try
                with timeout of 2 seconds
                    set testApp to first application process whose unix id is appPid
                    if taskName is "window-focused" then
                        if frontmost of testApp is false then return ""
                        tell testApp
                            set focusedWindow to value of attribute "AXFocusedWindow"
                            if focusedWindow is not missing value and name of focusedWindow is ownerTitle then return "focused"
                            return ""
                        end tell
                    end if
                    if taskName is "dismiss-warning" or taskName is "find-warning" or taskName is "find-load-error" or taskName is "retry-load" then
                        set buttonName to "OK"
                        if taskName is "retry-load" then set buttonName to "Retry"
                        -- RFD presents a parented NSAlert as a sheet on its remote window.
                        tell testApp
                            set ownerWindow to first window whose name is ownerTitle
                            repeat with warningSheet in sheets of ownerWindow
                                set controls to entire contents of warningSheet
                                repeat with elementRef in controls
                                    if role of elementRef is "AXStaticText" or role of elementRef is "AXTextArea" then
                                        set messageText to value of elementRef
                                        if messageText is not missing value and messageText contains fieldValue then
                                            if taskName is "find-warning" or taskName is "find-load-error" then return messageText
                                            repeat with buttonRef in controls
                                                if role of buttonRef is "AXButton" and name of buttonRef is buttonName then
                                                    click buttonRef
                                                    return
                                                end if
                                            end repeat
                                            error "Missing button in remote window sheet: " & buttonName
                                        end if
                                    end if
                                end repeat
                            end repeat
                        end tell
                        if taskName is "find-warning" or taskName is "find-load-error" then return ""
                        error "Cannot find a warning sheet containing " & fieldValue & " on " & ownerTitle
                    end if
                    set frontmost of testApp to true
                    tell testApp
                        if taskName is "connect-open" then
                            if ownerTitle is not "" then
                                set ownedWindow to first window whose name is ownerTitle
                                perform action "AXRaise" of ownedWindow
                                set focusedWindow to value of attribute "AXFocusedWindow"
                                if focusedWindow is missing value then error "No focused window"
                                if name of focusedWindow is not ownerTitle then error "Expected focus on " & ownerTitle
                            end if
                            click menu item "Connect to Server…" of menu 1 of menu bar item "File" of menu bar 1
                        else if taskName is "connect-exists" then
                            if exists (first window whose name is "Connect to Server…") then return "open"
                            return ""
                        else if taskName starts with "connect-" then
                            set promptWindow to first window whose name is "Connect to Server…"
                            set controls to entire contents of promptWindow
                            if taskName is "connect-select" then
                                repeat with elementRef in controls
                                    if role of elementRef is "AXPopUpButton" then
                                        -- AppKit can expose the menu while the pop-up is closed.
                                        perform action "AXPress" of elementRef
                                        click (first menu item of menu 1 of elementRef whose name is fieldValue)
                                        return
                                    end if
                                end repeat
                                error "Saved servers menu missing"
                            else if taskName is "connect-saved-state" then
                                set selectedServer to false
                                set canRemove to false
                                repeat with elementRef in controls
                                    if role of elementRef is "AXPopUpButton" and value of elementRef is fieldValue then
                                        set selectedServer to true
                                    else if role of elementRef is "AXButton" and name of elementRef is "Remove saved server" and enabled of elementRef then
                                        set canRemove to true
                                    end if
                                end repeat
                                if selectedServer and canRemove then return
                                error "Saved server selection did not refresh: " & fieldValue
                            else if taskName is "connect-click" then
                                repeat with elementRef in controls
                                    if role of elementRef is "AXButton" and name of elementRef is fieldValue then
                                        click elementRef
                                        return
                                    end if
                                end repeat
                                error "Missing Connect dialog button " & fieldValue
                            else if taskName is "connect-approval-status" then
                                repeat with elementRef in controls
                                    if role of elementRef is "AXStaticText" then
                                        if value of elementRef is "Allow the unencrypted connection to use this address." then return
                                    end if
                                end repeat
                                error "LAN HTTP approval message missing"
                            else if taskName is "connect-check-http" or taskName is "connect-checked-http" or taskName is "connect-unchecked-http" then
                                repeat with elementRef in controls
                                    if role of elementRef is "AXCheckBox" then
                                        set expected to 0
                                        if taskName is "connect-checked-http" then set expected to 1
                                        if (value of elementRef as integer) is not expected then error "Unexpected LAN HTTP approval checkbox state"
                                        if taskName is "connect-check-http" then click elementRef
                                        return
                                    end if
                                end repeat
                                error "LAN HTTP approval checkbox missing"
                            else
                                set fields to {}
                                repeat with elementRef in controls
                                    if role of elementRef is "AXTextField" then set end of fields to contents of elementRef
                                end repeat
                                if (count of fields) < 2 then error "Missing server address or display name fields"
                                if taskName is "connect-edit-name" then
                                    set entryField to item 2 of fields
                                else
                                    set entryField to item 1 of fields
                                end if
                                if taskName is "connect-address" then return value of entryField
                                set focused of entryField to true
                                if taskName is "connect-enter" then
                                    key code 36
                                else
                                    keystroke "a" using {command down}
                                    keystroke fieldValue
                                end if
                                return
                            end if
                        else if taskName is "play" then
                            click menu item "Play in TorrPlayer" of menu 1 of menu bar item "File" of menu bar 1
                        else if taskName is "play-state" then
                            if enabled of menu item "Play in TorrPlayer" of menu 1 of menu bar item "File" of menu bar 1 then return "enabled"
                            return "disabled"
                        else if taskName is "close" then
                            if ownerTitle is "" then
                                click first button of window 1 whose subrole is "AXCloseButton"
                            else
                                set ownedWindow to first window whose name is ownerTitle
                                click first button of ownedWindow whose subrole is "AXCloseButton"
                            end if
                        else if taskName is "storage-observation" then
                            set ownedWindow to first window whose name is ownerTitle
                            repeat with elementRef in entire contents of ownedWindow
                                if role of elementRef is "AXStaticText" and value of elementRef is fieldValue then return
                            end repeat
                            error "Missing storage observation " & fieldValue & " in " & ownerTitle
                        else if taskName is "window-exists" then
                            if exists (first window whose name is ownerTitle) then return "open"
                            return ""
                        else
                            if taskName is "password" or taskName is "sign-in-visible" or taskName is "cancel-sign-in" then
                                set promptName to "Sign in to TorrPlay"
                            else
                                set promptName to "Play in TorrPlayer"
                            end if
                            set promptWindow to first window whose name is promptName
                            set controls to entire contents of promptWindow
                            if taskName is "sign-in-visible" or taskName is "cancel-sign-in" then
                                repeat with elementRef in controls
                                    if role of elementRef is "AXButton" and name of elementRef is "Cancel" then
                                        if taskName is "cancel-sign-in" then click elementRef
                                        return
                                    end if
                                end repeat
                                error "Cancel button missing from sign-in dialog"
                            else if taskName is "password" then
                                repeat with elementRef in controls
                                    if role of elementRef is "AXTextField" then
                                        set focused of elementRef to true
                                        keystroke fieldValue
                                        exit repeat
                                    end if
                                end repeat
                            else
                                repeat with elementRef in controls
                                    if role of elementRef is "AXButton" and name of elementRef is fieldValue then
                                        click elementRef
                                        return
                                    end if
                                end repeat
                                error "Profile button missing from " & promptName
                            end if
                            repeat with elementRef in controls
                                if role of elementRef is "AXButton" and name of elementRef is "Continue" then
                                    click elementRef
                                    return
                                end if
                            end repeat
                            error "Continue button missing from " & promptName
                        end if
                    end tell
                    return
                end timeout
            on error messageText number errorNumber
                if errorNumber is -1743 or errorNumber is -25211 then error messageText number errorNumber
                set lastError to messageText
            end try
            delay 0.2
        end repeat
        error "Could not drive native control for " & taskName & ": " & lastError
    end tell
end run
