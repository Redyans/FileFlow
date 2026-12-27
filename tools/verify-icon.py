"""Validate FileFlow's native Windows icon resources against its source ICO.

Usage: python tools/verify-icon.py path/to/FileFlow.exe output/directory
Requires Windows, Python 3.10+ and Pillow. Never starts the target program.
"""
from pathlib import Path
import ctypes
from ctypes import wintypes
from io import BytesIO
import json
import struct
import sys
from PIL import Image

kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
user32 = ctypes.WinDLL("user32", use_last_error=True)
shell32 = ctypes.WinDLL("shell32", use_last_error=True)
gdi32 = ctypes.WinDLL("gdi32", use_last_error=True)
kernel32.LoadLibraryExW.argtypes = (wintypes.LPCWSTR, wintypes.HANDLE, wintypes.DWORD)
kernel32.LoadLibraryExW.restype = wintypes.HMODULE
kernel32.FindResourceW.argtypes = (wintypes.HMODULE, ctypes.c_void_p, ctypes.c_void_p)
kernel32.FindResourceW.restype = ctypes.c_void_p
kernel32.LoadResource.argtypes = (wintypes.HMODULE, ctypes.c_void_p)
kernel32.LoadResource.restype = ctypes.c_void_p
kernel32.LockResource.argtypes = (ctypes.c_void_p,)
kernel32.LockResource.restype = ctypes.c_void_p
kernel32.SizeofResource.argtypes = (wintypes.HMODULE, ctypes.c_void_p)
kernel32.SizeofResource.restype = wintypes.DWORD
kernel32.FreeLibrary.argtypes = (wintypes.HMODULE,)
user32.LookupIconIdFromDirectoryEx.argtypes = (ctypes.c_void_p, wintypes.BOOL, ctypes.c_int, ctypes.c_int, wintypes.UINT)
user32.LookupIconIdFromDirectoryEx.restype = ctypes.c_int
shell32.ExtractIconExW.argtypes = (wintypes.LPCWSTR, ctypes.c_int, ctypes.POINTER(wintypes.HICON), ctypes.POINTER(wintypes.HICON), wintypes.UINT)
shell32.ExtractIconExW.restype = wintypes.UINT
user32.DestroyIcon.argtypes = (wintypes.HICON,)
gdi32.DeleteObject.argtypes = (wintypes.HGDIOBJ,)


class ICONINFO(ctypes.Structure):
    _fields_ = [("fIcon", wintypes.BOOL), ("xHotspot", wintypes.DWORD),
                ("yHotspot", wintypes.DWORD), ("hbmMask", wintypes.HBITMAP),
                ("hbmColor", wintypes.HBITMAP)]


class BITMAP(ctypes.Structure):
    _fields_ = [("bmType", wintypes.LONG), ("bmWidth", wintypes.LONG),
                ("bmHeight", wintypes.LONG), ("bmWidthBytes", wintypes.LONG),
                ("bmPlanes", wintypes.WORD), ("bmBitsPixel", wintypes.WORD),
                ("bmBits", ctypes.c_void_p)]


user32.GetIconInfo.argtypes = (wintypes.HICON, ctypes.POINTER(ICONINFO))
gdi32.GetObjectW.argtypes = (wintypes.HGDIOBJ, ctypes.c_int, ctypes.c_void_p)


def require(ok, message):
    if not ok:
        raise AssertionError(message)


def resource(module, kind, identifier):
    handle = kernel32.FindResourceW(module, identifier, kind)
    require(handle, f"Missing native resource type {kind}, id {identifier}")
    data = kernel32.LoadResource(module, handle)
    address = kernel32.LockResource(data)
    require(address, f"Cannot read native resource {identifier}")
    return ctypes.string_at(address, kernel32.SizeofResource(module, handle))


def inspect_handle(handle):
    info, bitmap = ICONINFO(), BITMAP()
    require(user32.GetIconInfo(handle, ctypes.byref(info)), "GetIconInfo failed")
    try:
        require(gdi32.GetObjectW(info.hbmColor, ctypes.sizeof(bitmap), ctypes.byref(bitmap)), "GetObjectW failed")
        return {"width": bitmap.bmWidth, "height": bitmap.bmHeight, "bits_per_pixel": bitmap.bmBitsPixel}
    finally:
        for bitmap_handle in (info.hbmColor, info.hbmMask):
            if bitmap_handle:
                gdi32.DeleteObject(bitmap_handle)


def verify(exe, out):
    source = (Path(__file__).resolve().parent.parent / "assets" / "FileFlow.ico").read_bytes()
    source_count = struct.unpack_from("<H", source, 4)[0]
    require(source_count == 9, "Source ICO must contain nine sizes")
    source_layers = {}
    for i in range(source_count):
        w, h, colors, zero, planes, bits, length, offset = struct.unpack_from("<BBBBHHII", source, 6 + i * 16)
        source_layers[(w or 256, h or 256)] = source[offset:offset + length]
    module = kernel32.LoadLibraryExW(str(exe), None, 0x22)
    require(module, "LoadLibraryExW could not open executable as data")
    try:
        group = resource(module, 14, 1)
        reserved, kind, count = struct.unpack_from("<HHH", group)
        require((reserved, kind, count) == (0, 1, 9), "Unexpected RT_GROUP_ICON directory")
        group_buffer = ctypes.create_string_buffer(group)
        report = {"exe": str(exe), "native_group_count": int(shell32.ExtractIconExW(str(exe), -1, None, None, 0)), "layers": []}
        require(report["native_group_count"] == 1, "ExtractIconExW did not find the expected icon group")
        ico = bytearray(struct.pack("<HHH", 0, 1, count))
        payloads = []
        offset = 6 + 16 * count
        for i in range(count):
            w, h, colors, zero, planes, bits, length, identifier = struct.unpack_from("<BBBBHHIH", group, 6 + i * 14)
            width, height = w or 256, h or 256
            require(planes == 1 and bits == 32, f"{width}px is not a 32-bit icon")
            layer = resource(module, 3, identifier)
            require(len(layer) == length, f"{width}px resource length mismatch")
            require(layer == source_layers[(width, height)], f"{width}px embedded pixels differ from ICO")
            single = struct.pack("<HHHBBBBHHII", 0, 1, 1, w, h, 0, 0, 1, 32, len(layer), 22) + layer
            image = Image.open(BytesIO(single)).convert("RGBA")
            alpha = image.getchannel("A")
            extrema = alpha.getextrema()
            require(extrema == (0, 255), f"{width}px lost its transparency")
            require(any(0 < a < 255 for a in alpha.tobytes()), f"{width}px lacks smooth alpha edges")
            selected = user32.LookupIconIdFromDirectoryEx(group_buffer, True, width, height, 0)
            require(selected == identifier, f"Windows selected an unexpected resource for {width}px")
            report["layers"].append({"width": width, "height": height, "planes": planes, "bits_per_pixel": bits, "alpha_min": extrema[0], "alpha_max": extrema[1], "native_resource_id": identifier, "windows_selected_resource_id": selected, "matches_source": True})
            ico.extend(struct.pack("<BBBBHHII", w, h, 0, 0, planes, bits, length, offset))
            offset += length
            payloads.append(layer)
        large, small = wintypes.HICON(), wintypes.HICON()
        extracted_count = shell32.ExtractIconExW(str(exe), 0, ctypes.byref(large), ctypes.byref(small), 1)
        require(extracted_count >= 1 and large.value and small.value, "ExtractIconExW extraction failed")
        try:
            report["extracted_handle_count"] = extracted_count
            report["extracted_large"] = inspect_handle(large)
            report["extracted_small"] = inspect_handle(small)
        finally:
            for handle in (large, small):
                if handle:
                    user32.DestroyIcon(handle)
        out.mkdir(parents=True, exist_ok=True)
        (out / "FileFlow-extracted.ico").write_bytes(ico + b"".join(payloads))
        (out / "icon-verification.json").write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
        print(json.dumps(report, ensure_ascii=False, indent=2))
    finally:
        kernel32.FreeLibrary(module)


if __name__ == "__main__":
    require(len(sys.argv) == 3, __doc__)
    verify(Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())
