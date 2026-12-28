import ctypes
import os
import struct
import sys

RT_ICON = 3
RT_GROUP_ICON = 14
RT_MANIFEST = 24
LANG_EN_US = 1033
LOAD_LIBRARY_AS_DATAFILE = 0x00000002
LOAD_LIBRARY_AS_IMAGE_RESOURCE = 0x00000020


def embed_ico(k32, handle, ico_path: str):
    if not os.path.isfile(ico_path):
        raise FileNotFoundError(f"Icon file not found: {ico_path}")
    with open(ico_path, "rb") as f:
        ico = f.read()
    if len(ico) < 6:
        raise ValueError(f"Invalid ICO file (too short): {ico_path}")
    reserved, img_type, count = struct.unpack_from("<HHH", ico, 0)
    if reserved != 0 or img_type != 1 or count == 0:
        raise ValueError(f"Invalid ICO file: {ico_path}")
    if len(ico) < 6 + count * 16:
        raise ValueError(f"Invalid ICO directory table: {ico_path}")

    # Build GRPICONDIR + GRPICONDIRENTRY array (each 14 bytes instead of 16)
    grp_buf = bytearray(struct.pack("<HHH", 0, 1, count))
    for i in range(count):
        entry_off = 6 + i * 16
        width, height, color_count, res, planes, bit_count, bytes_in_res, image_off = (
            struct.unpack_from("<BBBBHHII", ico, entry_off)
        )
        if bytes_in_res == 0 or image_off + bytes_in_res > len(ico):
            raise ValueError(
                f"Invalid ICO entry #{i + 1} bounds in {ico_path}: "
                f"offset={image_off}, size={bytes_in_res}, total={len(ico)}"
            )
        icon_id = i + 1
        img_bytes = ico[image_off : image_off + bytes_in_res]
        ok = k32.UpdateResourceW(
            handle,
            ctypes.c_void_p(RT_ICON),
            ctypes.c_void_p(icon_id),
            LANG_EN_US,
            img_bytes,
            len(img_bytes),
        )
        if not ok:
            raise OSError(f"UpdateResourceW(RT_ICON #{icon_id}) failed: {ctypes.get_last_error()}")
        grp_buf.extend(
            struct.pack(
                "<BBBBHHIH",
                width,
                height,
                color_count,
                res,
                planes or 1,
                bit_count or 32,
                bytes_in_res,
                icon_id,
            )
        )

    grp_bytes = bytes(grp_buf)
    ok = k32.UpdateResourceW(
        handle,
        ctypes.c_void_p(RT_GROUP_ICON),
        ctypes.c_void_p(1),
        LANG_EN_US,
        grp_bytes,
        len(grp_bytes),
    )
    if not ok:
        raise OSError(f"UpdateResourceW(RT_GROUP_ICON) failed: {ctypes.get_last_error()}")
    return count


def verify_embedded_resources(k32, exe_path: str, expected_icon_count: int):
    k32.LoadLibraryExW.argtypes = [ctypes.c_wchar_p, ctypes.c_void_p, ctypes.c_uint32]
    k32.LoadLibraryExW.restype = ctypes.c_void_p
    k32.FreeLibrary.argtypes = [ctypes.c_void_p]
    k32.FreeLibrary.restype = ctypes.c_int
    k32.FindResourceW.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]
    k32.FindResourceW.restype = ctypes.c_void_p

    mod = k32.LoadLibraryExW(
        exe_path,
        None,
        LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
    )
    if not mod:
        raise OSError(f"LoadLibraryExW verify failed: {ctypes.get_last_error()}")
    try:
        if not k32.FindResourceW(mod, ctypes.c_void_p(1), ctypes.c_void_p(RT_MANIFEST)):
            raise RuntimeError("Verification failed: RT_MANIFEST #1 is missing")
        if expected_icon_count > 0:
            if not k32.FindResourceW(mod, ctypes.c_void_p(1), ctypes.c_void_p(RT_GROUP_ICON)):
                raise RuntimeError("Verification failed: RT_GROUP_ICON #1 is missing")
            for icon_id in range(1, expected_icon_count + 1):
                if not k32.FindResourceW(mod, ctypes.c_void_p(icon_id), ctypes.c_void_p(RT_ICON)):
                    raise RuntimeError(f"Verification failed: RT_ICON #{icon_id} is missing")
    finally:
        k32.FreeLibrary(mod)


def main():
    if len(sys.argv) not in (3, 4):
        print("Usage: embed_manifest.py <exe_path> <manifest_path> [ico_path]", file=sys.stderr)
        sys.exit(2)
    exe_path, manifest_path = sys.argv[1], sys.argv[2]
    ico_path = sys.argv[3] if len(sys.argv) == 4 else None

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.BeginUpdateResourceW.argtypes = [ctypes.c_wchar_p, ctypes.c_int]
    k32.BeginUpdateResourceW.restype = ctypes.c_void_p
    k32.UpdateResourceW.argtypes = [
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_uint16,
        ctypes.c_void_p,
        ctypes.c_uint32,
    ]
    k32.UpdateResourceW.restype = ctypes.c_int
    k32.EndUpdateResourceW.argtypes = [ctypes.c_void_p, ctypes.c_int]
    k32.EndUpdateResourceW.restype = ctypes.c_int

    with open(manifest_path, "rb") as f:
        manifest_data = f.read()

    handle = k32.BeginUpdateResourceW(exe_path, 0)
    if not handle:
        raise OSError(f"BeginUpdateResourceW failed: {ctypes.get_last_error()}")

    try:
        ok = k32.UpdateResourceW(
            handle,
            ctypes.c_void_p(RT_MANIFEST),
            ctypes.c_void_p(1),
            LANG_EN_US,
            manifest_data,
            len(manifest_data),
        )
        if not ok:
            raise OSError(f"UpdateResourceW(RT_MANIFEST) failed: {ctypes.get_last_error()}")

        icon_count = 0
        if ico_path:
            icon_count = embed_ico(k32, handle, ico_path)
    except Exception:
        k32.EndUpdateResourceW(handle, 1)
        raise

    if not k32.EndUpdateResourceW(handle, 0):
        raise OSError(f"EndUpdateResourceW failed: {ctypes.get_last_error()}")

    verify_embedded_resources(k32, exe_path, icon_count)
    print(f"Embedded & verified RT_MANIFEST ({len(manifest_data)} bytes) + {icon_count} icon sizes into {exe_path}")


if __name__ == "__main__":
    main()
