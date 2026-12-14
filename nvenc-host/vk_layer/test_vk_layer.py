#!/usr/bin/env python3
"""Integration test for `libcranvr_vk_layer.so` against a real Vulkan ICD.

Verifies:
1. `cranvr_vk_layer.json` manifest validity and symbol exports.
2. Bind-then-tag tiled (`VK_IMAGE_TILING_OPTIMAL`, `pitch == 0`) export via `OP_REGISTER` + `SCM_RIGHTS`.
3. Tag-then-bind linear (`VK_IMAGE_TILING_LINEAR`, `pitch > 0`) export via `OP_REGISTER` + `SCM_RIGHTS`.
4. Slot replacement: destroying an old replaced image does NOT unregister the replacement slot;
   destroying the active image DOES send `OP_UNREGISTER`.
5. Negative controls: untagged image, non-exportable image, exportable image bound to non-exportable
   memory, and out-of-range slot tag (`cranvr_stereo_slot_9`) produce zero socket messages.
6. `vkDestroyDevice` unregisters remaining active slots cleanly.
7. Unset `CRANVR_SLOT_SOCKET` runs cleanly as a transparent pass-through.
"""
import json
import os
import socket
import struct
import subprocess
import tempfile
import threading
from pathlib import Path

HERE = Path(__file__).resolve().parent
MAGIC = 0x4356534C
VERSION = 1
OP_REGISTER = 1
OP_UNREGISTER = 2
MSG_FMT = "<IHHIIQQ"
MSG_LEN = struct.calcsize(MSG_FMT)

HARNESS_C = r"""
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vulkan.h>

static int find_mem_type(const VkPhysicalDeviceMemoryProperties *mp, uint32_t bits,
                         VkMemoryPropertyFlags req) {
    for (uint32_t i = 0; i < mp->memoryTypeCount; i++) {
        if ((bits & (1u << i)) && (mp->memoryTypes[i].propertyFlags & req) == req) {
            return (int)i;
        }
    }
    for (uint32_t i = 0; i < mp->memoryTypeCount; i++) {
        if (bits & (1u << i)) return (int)i;
    }
    return -1;
}

static void set_name(PFN_vkSetDebugUtilsObjectNameEXT fn, VkDevice dev, VkImage img, const char *name) {
    VkDebugUtilsObjectNameInfoEXT ni = {
        .sType = VK_STRUCTURE_TYPE_DEBUG_UTILS_OBJECT_NAME_INFO_EXT,
        .objectType = VK_OBJECT_TYPE_IMAGE,
        .objectHandle = (uint64_t)(uintptr_t)img,
        .pObjectName = name,
    };
    if (fn(dev, &ni) != VK_SUCCESS) {
        fprintf(stderr, "vkSetDebugUtilsObjectNameEXT(%s) failed\n", name);
        exit(10);
    }
}

static void make_image(VkDevice dev, const VkPhysicalDeviceMemoryProperties *mp,
                       VkImageTiling tiling, int img_ext, int mem_ext, int defer_bind,
                       VkImage *out_img, VkDeviceMemory *out_mem) {
    VkExternalMemoryImageCreateInfo emi = {
        .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    VkImageCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = img_ext ? &emi : NULL,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = VK_FORMAT_B8G8R8A8_UNORM,
        .extent = { 128, 64, 1 },
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = tiling,
        .usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    if (vkCreateImage(dev, &ici, NULL, out_img) != VK_SUCCESS) {
        fprintf(stderr, "vkCreateImage failed\n");
        exit(11);
    }
    VkMemoryRequirements mr;
    vkGetImageMemoryRequirements(dev, *out_img, &mr);
    int mt = find_mem_type(mp, mr.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mt < 0) exit(12);
    VkMemoryDedicatedAllocateInfo dai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
        .image = *out_img,
    };
    VkExportMemoryAllocateInfo eai = {
        .sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
        .pNext = &dai,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    VkMemoryAllocateInfo mai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .pNext = mem_ext ? (void *)&eai : (void *)&dai,
        .allocationSize = mr.size,
        .memoryTypeIndex = (uint32_t)mt,
    };
    if (vkAllocateMemory(dev, &mai, NULL, out_mem) != VK_SUCCESS) {
        fprintf(stderr, "vkAllocateMemory failed\n");
        exit(13);
    }
    if (!defer_bind) {
        if (vkBindImageMemory(dev, *out_img, *out_mem, 0) != VK_SUCCESS) {
            fprintf(stderr, "vkBindImageMemory failed\n");
            exit(14);
        }
    }
}

int main(void) {
    const char *inst_exts[] = { VK_EXT_DEBUG_UTILS_EXTENSION_NAME };
    VkApplicationInfo app = {
        .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .pApplicationName = "cranvr-layer-test",
        .apiVersion = VK_API_VERSION_1_1,
    };
    VkInstanceCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &app,
        .enabledExtensionCount = 1,
        .ppEnabledExtensionNames = inst_exts,
    };
    VkInstance inst = VK_NULL_HANDLE;
    if (vkCreateInstance(&ici, NULL, &inst) != VK_SUCCESS) {
        fprintf(stderr, "vkCreateInstance failed\n");
        return 2;
    }
    uint32_t count = 1;
    VkPhysicalDevice pdev = VK_NULL_HANDLE;
    if (vkEnumeratePhysicalDevices(inst, &count, &pdev) != VK_SUCCESS || count == 0) {
        fprintf(stderr, "no Vulkan physical device\n");
        return 3;
    }
    VkPhysicalDeviceMemoryProperties mp;
    vkGetPhysicalDeviceMemoryProperties(pdev, &mp);

    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .queueFamilyIndex = 0,
        .queueCount = 1,
        .pQueuePriorities = &prio,
    };
    const char *dev_exts[] = { VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME };
    VkDeviceCreateInfo dci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &qci,
        .enabledExtensionCount = 1,
        .ppEnabledExtensionNames = dev_exts,
    };
    VkDevice dev = VK_NULL_HANDLE;
    if (vkCreateDevice(pdev, &dci, NULL, &dev) != VK_SUCCESS) {
        fprintf(stderr, "vkCreateDevice failed\n");
        return 4;
    }
    PFN_vkSetDebugUtilsObjectNameEXT set_dbg =
        (PFN_vkSetDebugUtilsObjectNameEXT)vkGetInstanceProcAddr(inst, "vkSetDebugUtilsObjectNameEXT");
    if (!set_dbg) {
        fprintf(stderr, "missing vkSetDebugUtilsObjectNameEXT\n");
        return 5;
    }

    /* Case A: bind-then-tag tiled optimal -> OP_REGISTER slot 0, pitch == 0 */
    VkImage img0_old = VK_NULL_HANDLE;
    VkDeviceMemory mem0_old = VK_NULL_HANDLE;
    make_image(dev, &mp, VK_IMAGE_TILING_OPTIMAL, 1, 1, 0, &img0_old, &mem0_old);
    set_name(set_dbg, dev, img0_old, "cranvr_stereo_slot_0");

    /* Case B: tag-then-bind linear -> OP_REGISTER slot 1, pitch > 0 */
    VkImage img1 = VK_NULL_HANDLE;
    VkDeviceMemory mem1 = VK_NULL_HANDLE;
    make_image(dev, &mp, VK_IMAGE_TILING_LINEAR, 1, 1, 1, &img1, &mem1);
    set_name(set_dbg, dev, img1, "cranvr_stereo_slot_1");
    if (vkBindImageMemory(dev, img1, mem1, 0) != VK_SUCCESS) return 15;

    /* Case C: replace slot 0 using DXVK cookie suffix, destroy old (must NOT unregister), destroy new (MUST unregister) */
    VkImage img0_new = VK_NULL_HANDLE;
    VkDeviceMemory mem0_new = VK_NULL_HANDLE;
    make_image(dev, &mp, VK_IMAGE_TILING_OPTIMAL, 1, 1, 0, &img0_new, &mem0_new);
    set_name(set_dbg, dev, img0_new, "cranvr_stereo_slot_0 (11)");
    vkDestroyImage(dev, img0_old, NULL);
    vkFreeMemory(dev, mem0_old, NULL);
    vkDestroyImage(dev, img0_new, NULL);
    vkFreeMemory(dev, mem0_new, NULL);

    /* Case D: negative controls (must emit ZERO socket messages) */
    VkImage img_untagged = VK_NULL_HANDLE, img_no_img_ext = VK_NULL_HANDLE, img_no_mem_ext = VK_NULL_HANDLE;
    VkDeviceMemory mem_untagged = VK_NULL_HANDLE, mem_no_img_ext = VK_NULL_HANDLE, mem_no_mem_ext = VK_NULL_HANDLE;
    make_image(dev, &mp, VK_IMAGE_TILING_OPTIMAL, 1, 1, 0, &img_untagged, &mem_untagged);
    set_name(set_dbg, dev, img_untagged, "unrelated_texture");
    set_name(set_dbg, dev, img_untagged, "cranvr_stereo_slot_9");
    set_name(set_dbg, dev, img_untagged, "cranvr_stereo_slot_0_extra");
    make_image(dev, &mp, VK_IMAGE_TILING_OPTIMAL, 0, 1, 0, &img_no_img_ext, &mem_no_img_ext);
    set_name(set_dbg, dev, img_no_img_ext, "cranvr_stereo_slot_2");
    make_image(dev, &mp, VK_IMAGE_TILING_OPTIMAL, 1, 0, 0, &img_no_mem_ext, &mem_no_mem_ext);
    set_name(set_dbg, dev, img_no_mem_ext, "cranvr_stereo_slot_3");

    vkDestroyImage(dev, img_untagged, NULL);
    vkFreeMemory(dev, mem_untagged, NULL);
    vkDestroyImage(dev, img_no_img_ext, NULL);
    vkFreeMemory(dev, mem_no_img_ext, NULL);
    vkDestroyImage(dev, img_no_mem_ext, NULL);
    vkFreeMemory(dev, mem_no_mem_ext, NULL);

    /* Case E: leave slot 1 alive until vkDestroyDevice -> MUST unregister slot 1; NULL destroy is a no-op */
    vkDestroyDevice(VK_NULL_HANDLE, NULL);
    vkDestroyDevice(dev, NULL);
    vkDestroyInstance(VK_NULL_HANDLE, NULL);
    vkDestroyInstance(inst, NULL);
    return 0;
}
"""


def run_mock_receiver(sock_path: Path, events: list, stop: threading.Event):
    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(str(sock_path))
    srv.listen(16)
    srv.settimeout(0.1)
    try:
        while not stop.is_set():
            try:
                conn, _ = srv.accept()
            except socket.timeout:
                continue
            with conn:
                conn.settimeout(2.0)
                buf = bytearray()
                fds = []
                while len(buf) < MSG_LEN:
                    chunk, anc, _, _ = conn.recvmsg(MSG_LEN - len(buf), socket.CMSG_SPACE(16))
                    if not chunk:
                        break
                    buf.extend(chunk)
                    for lvl, typ, data in anc:
                        if lvl == socket.SOL_SOCKET and typ == socket.SCM_RIGHTS:
                            fds.extend(struct.unpack(f"{len(data) // 4}i", data[: (len(data) // 4) * 4]))
                if len(buf) != MSG_LEN:
                    for fd in fds:
                        os.close(fd)
                    continue
                magic, ver, op, slot_id, pitch, mem_size, offset = struct.unpack(MSG_FMT, bytes(buf))
                assert magic == MAGIC and ver == VERSION, (magic, ver)
                fd_valid = False
                if fds:
                    try:
                        os.fstat(fds[0])
                        fd_valid = True
                    finally:
                        for fd in fds:
                            os.close(fd)
                events.append((op, slot_id, pitch, mem_size, offset, len(fds), fd_valid))
                conn.sendall(b"\x00")
    finally:
        srv.close()


def main():
    manifest = json.loads((HERE / "cranvr_vk_layer.json").read_text(encoding="utf-8"))
    layer = manifest["layer"]
    assert layer["name"] == "VK_LAYER_CRANVR_slot_export"
    assert layer["enable_environment"]["CRANVR_VK_LAYER"] == "1"
    assert layer["functions"]["vkNegotiateLoaderLayerInterfaceVersion"] == "vkNegotiateLoaderLayerInterfaceVersion"

    with tempfile.TemporaryDirectory(prefix="cranvr_vk_layer_test_") as td:
        td_path = Path(td)
        so_path = td_path / "libcranvr_vk_layer.so"
        subprocess.run(
            [
                "cc", "-O2", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC",
                str(HERE / "cranvr_vk_layer.c"), "-o", str(so_path), "-lpthread",
            ],
            check=True,
        )
        layer_dir = td_path / "layers"
        layer_dir.mkdir()
        test_manifest = json.loads(json.dumps(manifest))
        test_manifest["layer"]["library_path"] = str(so_path)
        (layer_dir / "cranvr_vk_layer.json").write_text(json.dumps(test_manifest), encoding="utf-8")

        harness_c = td_path / "harness.c"
        harness_bin = td_path / "harness"
        harness_c.write_text(HARNESS_C, encoding="utf-8")
        subprocess.run(
            ["cc", "-O2", "-Wall", "-Wextra", "-Werror", str(harness_c), "-o", str(harness_bin), "-lvulkan"],
            check=True,
        )

        sock_path = td_path / "slots.sock"
        events = []
        stop = threading.Event()
        th = threading.Thread(target=run_mock_receiver, args=(sock_path, events, stop), daemon=True)
        th.start()
        try:
            env = os.environ.copy()
            env["VK_ADD_IMPLICIT_LAYER_PATH"] = str(layer_dir)
            env["CRANVR_VK_LAYER"] = "1"
            env["CRANVR_SLOT_SOCKET"] = str(sock_path)
            res = subprocess.run([str(harness_bin)], env=env, text=True, capture_output=True, check=True)
        finally:
            stop.set()
            th.join(timeout=2)

        assert len(events) == 5, f"expected exactly 5 events, got {events}\nstderr={res.stderr}"
        # 0: slot 0 tiled register
        assert events[0][0] == OP_REGISTER and events[0][1] == 0 and events[0][2] == 0
        assert events[0][3] >= 128 * 64 * 4 and events[0][4] == 0 and events[0][5] == 1 and events[0][6]
        # 1: slot 1 linear tag-then-bind register
        assert events[1][0] == OP_REGISTER and events[1][1] == 1 and events[1][2] >= 128 * 4
        assert events[1][3] >= 128 * 64 * 4 and events[1][5] == 1 and events[1][6]
        # 2: slot 0 replacement register
        assert events[2][0] == OP_REGISTER and events[2][1] == 0 and events[2][2] == 0
        assert events[2][5] == 1 and events[2][6]
        # 3: slot 0 unregister ONLY when new image destroyed (not when old replaced image destroyed)
        assert events[3] == (OP_UNREGISTER, 0, 0, 0, 0, 0, False), events[3]
        # 4: slot 1 unregister on vkDestroyDevice
        assert events[4] == (OP_UNREGISTER, 1, 0, 0, 0, 0, False), events[4]
        assert "lacks exportable FD backing" in res.stderr, res.stderr

        # Transparent pass-through when CRANVR_SLOT_SOCKET is unset
        env_off = os.environ.copy()
        env_off["VK_ADD_IMPLICIT_LAYER_PATH"] = str(layer_dir)
        env_off["CRANVR_VK_LAYER"] = "1"
        env_off.pop("CRANVR_SLOT_SOCKET", None)
        subprocess.run([str(harness_bin)], env=env_off, text=True, capture_output=True, check=True)

        # Delayed listener: socket appears 150ms after harness starts; bounded retry must succeed.
        delayed_sock = td_path / "delayed.sock"
        delayed_events = []
        delayed_stop = threading.Event()

        def start_delayed():
            import time
            time.sleep(0.15)
            run_mock_receiver(delayed_sock, delayed_events, delayed_stop)

        dth = threading.Thread(target=start_delayed, daemon=True)
        dth.start()
        try:
            env_del = os.environ.copy()
            env_del["VK_ADD_IMPLICIT_LAYER_PATH"] = str(layer_dir)
            env_del["CRANVR_VK_LAYER"] = "1"
            env_del["CRANVR_SLOT_SOCKET"] = str(delayed_sock)
            subprocess.run([str(harness_bin)], env=env_del, text=True, capture_output=True, check=True)
        finally:
            delayed_stop.set()
            dth.join(timeout=2)
        assert len(delayed_events) == 5, f"delayed listener expected 5 events, got {delayed_events}"

    print("PASS libcranvr_vk_layer.so (tiled+linear export, tag-before-bind, replacement, delayed listener, negative controls, destroy cleanup)")


if __name__ == "__main__":
    main()
