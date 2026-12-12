# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Inspect and operate the actual TorrPlayer window."""

import subprocess
import sys
from pathlib import Path


def companion_pid(desktop_pid):
    if sys.platform == "win32":
        command = (
            "Get-CimInstance Win32_Process -ErrorAction Stop "
            f'-Filter "ParentProcessId = {desktop_pid} AND Name = \'torrplayer.exe\'" '
            "| Select-Object -ExpandProperty ProcessId"
        )
        output = subprocess.check_output(
            ["powershell.exe", "-NoProfile", "-Command", command], text=True, timeout=10,
        )
        matches = [int(line) for line in output.splitlines() if line.strip()]
    else:
        output = subprocess.check_output(["ps", "-axww", "-o", "ppid=,pid=,comm="], text=True, timeout=10)
        matches = []
        for line in output.splitlines():
            fields = line.split(maxsplit=2)
            if len(fields) != 3:
                continue
            parent, pid, command = fields
            if int(parent) == desktop_pid and Path(command).name == "torrplayer":
                matches.append(int(pid))
    if len(matches) > 1:
        raise RuntimeError(f"the test desktop process started several TorrPlayer companions: {matches}")
    return matches[0] if matches else None


class WindowsVideo:
    def __init__(self):
        import ctypes
        from ctypes import wintypes

        self.ct = ctypes
        self.types = wintypes
        self.owner_pid = None
        self.user = ctypes.WinDLL("user32", use_last_error=True)
        self.gdi = ctypes.WinDLL("gdi32", use_last_error=True)
        self.visit = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
        self.user.EnumWindows.argtypes = [self.visit, wintypes.LPARAM]
        self.user.GetWindowThreadProcessId.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.DWORD)]
        self.user.GetWindowTextW.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
        self.user.IsWindowVisible.argtypes = [wintypes.HWND]
        self.user.GetClientRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
        self.user.ClientToScreen.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.POINT)]
        self.user.WindowFromPoint.argtypes = [wintypes.POINT]
        self.user.WindowFromPoint.restype = wintypes.HWND
        self.user.GetAncestor.argtypes = [wintypes.HWND, wintypes.UINT]
        self.user.GetAncestor.restype = wintypes.HWND
        self.user.GetDC.argtypes = [wintypes.HWND]
        self.user.GetDC.restype = wintypes.HDC
        self.user.ReleaseDC.argtypes = [wintypes.HWND, wintypes.HDC]
        self.user.SetForegroundWindow.argtypes = [wintypes.HWND]
        self.user.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
        self.gdi.GetPixel.argtypes = [wintypes.HDC, ctypes.c_int, ctypes.c_int]
        self.gdi.GetPixel.restype = wintypes.DWORD
        # Keep window coordinates in the same pixel space as GetPixel.
        self.user.SetProcessDPIAware()

    def window(self):
        matches = []

        @self.visit
        def match(hwnd, _context):
            pid = self.types.DWORD()
            self.user.GetWindowThreadProcessId(hwnd, self.ct.byref(pid))
            if pid.value == self.owner_pid and self.user.IsWindowVisible(hwnd):
                title = self.ct.create_unicode_buffer(256)
                self.user.GetWindowTextW(hwnd, title, len(title))
                if title.value == "TorrPlayer":
                    matches.append(hwnd)
            return True

        self.user.EnumWindows(match, 0)
        return matches[0] if matches else None

    def visible(self):
        return self.window() is not None

    def close(self):
        hwnd = self.window()
        if not hwnd:
            raise RuntimeError("TorrPlayer has no Windows window")
        if not self.user.PostMessageW(hwnd, 0x10, 0, 0):  # WM_CLOSE
            raise self.ct.WinError(self.ct.get_last_error())

    def pixel(self):
        hwnd = self.window()
        if not hwnd or not self.user.IsWindowVisible(hwnd):
            return None
        self.user.SetForegroundWindow(hwnd)
        rect = self.types.RECT()
        if not self.user.GetClientRect(hwnd, self.ct.byref(rect)):
            return None
        point = self.types.POINT(rect.right * 3 // 10, rect.bottom * 3 // 10)
        if not self.user.ClientToScreen(hwnd, self.ct.byref(point)):
            return None
        # The composed video is sampled from the desktop. Do not sample an
        # unrelated window that still covers the player.
        top = self.user.WindowFromPoint(point)
        if not top or self.user.GetAncestor(top, 2) != hwnd:  # GA_ROOT
            return None
        dc = self.user.GetDC(None)
        try:
            value = self.gdi.GetPixel(dc, point.x, point.y)
        finally:
            self.user.ReleaseDC(None, dc)
        if value == 0xFFFFFFFF:
            return None
        return (value & 255, (value >> 8) & 255, (value >> 16) & 255)

    def switch(self, key):
        hwnd = self.window()
        if not hwnd:
            raise RuntimeError("TorrPlayer has no Windows window")
        self.user.SetForegroundWindow(hwnd)
        # GPUI consumes WM_KEYDOWN for the player shortcuts.
        for message, flags in ((0x100, 1), (0x101, 0xC0000001)):
            if not self.user.PostMessageW(hwnd, message, ord(key.upper()), flags):
                raise self.ct.WinError(self.ct.get_last_error())


class MacVideo:
    def __init__(self, root):
        self.owner_pid = None
        self.probe = root / "remote-video-probe"
        self.capture = root / "player-frame.png"
        subprocess.run(
            ["swiftc", str(Path(__file__).with_suffix(".swift")), "-o", str(self.probe)],
            check=True, timeout=90,
        )

    def pixel(self):
        output = subprocess.run([str(self.probe), str(self.owner_pid), str(self.capture)], check=False,
                                capture_output=True, text=True, timeout=8)
        if output.returncode == 2:
            return None
        if output.returncode:
            raise RuntimeError("could not capture TorrPlayer's window: " + output.stderr.strip())
        return tuple(int(channel) for channel in output.stdout.split())

    def visible(self):
        result = subprocess.run([str(self.probe), str(self.owner_pid)], capture_output=True, timeout=8)
        if result.returncode == 2:
            return False
        result.check_returncode()
        return True

    def close(self):
        if not self.visible():
            raise RuntimeError("TorrPlayer has no macOS window")
        script = Path(__file__).with_name("remote_native_ui.applescript")
        subprocess.run(["osascript", str(script), str(self.owner_pid), "close", ""], check=True, timeout=35)

    def switch(self, key):
        result = subprocess.run([str(self.probe), str(self.owner_pid), "--switch", key], timeout=10)
        if result.returncode == 2:
            raise RuntimeError("TorrPlayer has no macOS window")
        result.check_returncode()


def video_probe(root):
    return WindowsVideo() if sys.platform == "win32" else MacVideo(root)


def dominant(pixel, channel):
    return pixel is not None and pixel[channel] >= 115 and all(
        pixel[channel] - value >= 65 for index, value in enumerate(pixel) if index != channel
    )
