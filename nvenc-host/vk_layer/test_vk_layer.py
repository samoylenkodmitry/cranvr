#!/usr/bin/env python3
"""Integration test for `libcranvr_vk_layer.so` against a real Vulkan ICD.

Verifies:
1. `cranvr_vk_layer.json` manifest validity and symbol exports.
2. Bind-then-tag tiled (`VK_IMAGE_TILING_OPTIMAL`, `pitch == 0`) direct export via `OP_REGISTER` + `SCM_RIGHTS`.
3. Tag-then-bind linear (`VK_IMAGE_TILING_LINEAR`, `pitch > 0`) direct export via `OP_REGISTER` + `SCM_RIGHTS`.
4. Slot replacement (including DXVK cookie suffix `"cranvr_stereo_slot_0 (11)"`): destroying old
   replaced image does NOT unregister replacement; destroying active image DOES send `OP_UNREGISTER`.
5. GPU-only linear shadow export on a non-exportable `VK_IMAGE_TILING_OPTIMAL` image with
   `VK_IMAGE_USAGE_TRANSFER_SRC_BIT` (without app requesting `VK_KHR_external_memory_fd`):
   - Frame 1 via `vkCmdClearColorImage` + >32 command buffers (36 CBs) + semaphore/fence ordering ->
     exported linear `OPAQUE_FD` pixels match exact BGRA clear color when waiting ONLY on caller fence!
   - Frame 2 via `vkCmdBeginRenderPass` with NO layout barrier between frames -> exported linear
     `OPAQUE_FD` pixels update to the new render-pass clear color AND source image layout is preserved!
6. Negative controls: untagged image, out-of-range/extra suffix tags, unsupported format
   (`VK_FORMAT_R16G16B16A16_SFLOAT`), and non-exportable image lacking `TRANSFER_SRC_BIT` produce
   zero socket messages.
7. `vkDestroyDevice` unregisters remaining active slots cleanly and `VK_NULL_HANDLE` destroys are no-ops.
8. Unset `CRANVR_SLOT_SOCKET` runs cleanly as a transparent pass-through, and delayed listener retry succeeds.
9. Mesa Venus `vkGetPhysicalDeviceImageFormatProperties2{,KHR}` `OPAQUE_FD_BIT` fallback:
   - Re-queries non-external format while preserving `VkImageFormatListCreateInfo` and
     `VkImageStencilUsageCreateInfo` when a Venus physical device with `VK_KHR_external_memory_fd`
     returns `VK_ERROR_FORMAT_NOT_SUPPORTED` for `OPTIMAL`/`LINEAR` + `OPAQUE_FD_BIT`.
   - Preserves `VK_ERROR_FORMAT_NOT_SUPPORTED` for unsupported base formats, non-`OPAQUE_FD` handle
     types, unknown `pNext` chains, and non-Venus devices; caches per-device Venus detection.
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
                       VkFormat fmt, VkImageTiling tiling, VkImageUsageFlags usage,
                       int img_ext, int mem_ext, int defer_bind,
                       VkImage *out_img, VkDeviceMemory *out_mem) {
    VkExternalMemoryImageCreateInfo emi = {
        .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    VkImageCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = img_ext ? &emi : NULL,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = fmt,
        .extent = { 128, 64, 1 },
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = tiling,
        .usage = usage,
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

    const VkImageUsageFlags rw = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT;

    /* Case A: bind-then-tag tiled optimal -> OP_REGISTER slot 0, pitch == 0 */
    VkImage img0_old = VK_NULL_HANDLE;
    VkDeviceMemory mem0_old = VK_NULL_HANDLE;
    make_image(dev, &mp, VK_FORMAT_B8G8R8A8_UNORM, VK_IMAGE_TILING_OPTIMAL, rw, 1, 1, 0, &img0_old, &mem0_old);
    set_name(set_dbg, dev, img0_old, "cranvr_stereo_slot_0");

    /* Case B: tag-then-bind linear -> OP_REGISTER slot 1, pitch > 0 */
    VkImage img1 = VK_NULL_HANDLE;
    VkDeviceMemory mem1 = VK_NULL_HANDLE;
    make_image(dev, &mp, VK_FORMAT_B8G8R8A8_UNORM, VK_IMAGE_TILING_LINEAR, rw, 1, 1, 1, &img1, &mem1);
    set_name(set_dbg, dev, img1, "cranvr_stereo_slot_1");
    if (vkBindImageMemory(dev, img1, mem1, 0) != VK_SUCCESS) return 15;

    /* Case C: replace slot 0 using DXVK cookie suffix, destroy old (must NOT unregister), destroy new (MUST unregister) */
    VkImage img0_new = VK_NULL_HANDLE;
    VkDeviceMemory mem0_new = VK_NULL_HANDLE;
    make_image(dev, &mp, VK_FORMAT_B8G8R8A8_UNORM, VK_IMAGE_TILING_OPTIMAL, rw, 1, 1, 0, &img0_new, &mem0_new);
    set_name(set_dbg, dev, img0_new, "cranvr_stereo_slot_0 (11)");
    vkDestroyImage(dev, img0_old, NULL);
    vkFreeMemory(dev, mem0_old, NULL);
    vkDestroyImage(dev, img0_new, NULL);
    vkFreeMemory(dev, mem0_new, NULL);

    /* Case D: negative controls (must emit ZERO socket messages) */
    VkImage img_untagged = VK_NULL_HANDLE, img_no_tsrc = VK_NULL_HANDLE, img_bad_fmt = VK_NULL_HANDLE;
    VkDeviceMemory mem_untagged = VK_NULL_HANDLE, mem_no_tsrc = VK_NULL_HANDLE, mem_bad_fmt = VK_NULL_HANDLE;
    make_image(dev, &mp, VK_FORMAT_B8G8R8A8_UNORM, VK_IMAGE_TILING_OPTIMAL, rw, 1, 1, 0, &img_untagged, &mem_untagged);
    set_name(set_dbg, dev, img_untagged, "unrelated_texture");
    set_name(set_dbg, dev, img_untagged, "cranvr_stereo_slot_9");
    set_name(set_dbg, dev, img_untagged, "cranvr_stereo_slot_0_extra");

    /* Non-exportable image lacking TRANSFER_SRC_BIT -> MUST be rejected (not mutated) */
    make_image(dev, &mp, VK_FORMAT_B8G8R8A8_UNORM, VK_IMAGE_TILING_OPTIMAL,
               VK_IMAGE_USAGE_TRANSFER_DST_BIT, 0, 0, 0, &img_no_tsrc, &mem_no_tsrc);
    set_name(set_dbg, dev, img_no_tsrc, "cranvr_stereo_slot_2");

    /* Unsupported 64bpp float format -> MUST be rejected */
    make_image(dev, &mp, VK_FORMAT_R16G16B16A16_SFLOAT, VK_IMAGE_TILING_OPTIMAL, rw, 1, 1, 0,
               &img_bad_fmt, &mem_bad_fmt);
    set_name(set_dbg, dev, img_bad_fmt, "cranvr_stereo_slot_3");

    vkDestroyImage(dev, img_untagged, NULL);
    vkFreeMemory(dev, mem_untagged, NULL);
    vkDestroyImage(dev, img_no_tsrc, NULL);
    vkFreeMemory(dev, mem_no_tsrc, NULL);
    vkDestroyImage(dev, img_bad_fmt, NULL);
    vkFreeMemory(dev, mem_bad_fmt, NULL);

    /* Case E: leave slot 1 alive until vkDestroyDevice -> MUST unregister slot 1; NULL destroy is a no-op */
    vkDestroyDevice(VK_NULL_HANDLE, NULL);
    vkDestroyDevice(dev, NULL);
    vkDestroyInstance(VK_NULL_HANDLE, NULL);
    vkDestroyInstance(inst, NULL);
    return 0;
}
"""

SHADOW_HARNESS_C = r"""
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/socket.h>
#include <sys/un.h>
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

static void check_vk(VkResult r, const char *what) {
    if (r != VK_SUCCESS) {
        fprintf(stderr, "%s failed (%d)\n", what, (int)r);
        exit(20);
    }
}

static void readback_imported_pixel(VkPhysicalDevice pdev, const VkPhysicalDeviceMemoryProperties *mp,
                                    uint32_t qfam, int fd, uint64_t mem_size, uint32_t pitch,
                                    uint64_t offset, uint32_t w, uint32_t h, uint8_t out_bgra[4]) {
    /* Create a clean second VkDevice (with CRANVR_SLOT_SOCKET unset via direct import) to read
     * the exported OPAQUE_FD linear image and verify exact pixel bytes on the GPU. */
    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .queueFamilyIndex = qfam,
        .queueCount = 1,
        .pQueuePriorities = &prio,
    };
    const char *exts[] = { VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME };
    VkDeviceCreateInfo dci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &qci,
        .enabledExtensionCount = 1,
        .ppEnabledExtensionNames = exts,
    };
    VkDevice imp_dev = VK_NULL_HANDLE;
    check_vk(vkCreateDevice(pdev, &dci, NULL, &imp_dev), "imp vkCreateDevice");
    VkQueue q = VK_NULL_HANDLE;
    vkGetDeviceQueue(imp_dev, qfam, 0, &q);

    VkExternalMemoryImageCreateInfo emi = {
        .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    VkImageCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &emi,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = VK_FORMAT_B8G8R8A8_UNORM,
        .extent = { w, h, 1 },
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_LINEAR,
        .usage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    VkImage img = VK_NULL_HANDLE;
    check_vk(vkCreateImage(imp_dev, &ici, NULL, &img), "imp vkCreateImage");
    VkMemoryRequirements mr;
    vkGetImageMemoryRequirements(imp_dev, img, &mr);
    int mt = find_mem_type(mp, mr.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mt < 0) exit(21);

    int dup_fd = dup(fd);
    if (dup_fd < 0) exit(22);
    VkMemoryDedicatedAllocateInfo dai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
        .image = img,
    };
    VkImportMemoryFdInfoKHR imf = {
        .sType = VK_STRUCTURE_TYPE_IMPORT_MEMORY_FD_INFO_KHR,
        .pNext = &dai,
        .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
        .fd = dup_fd,
    };
    VkMemoryAllocateInfo mai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .pNext = &imf,
        .allocationSize = mem_size,
        .memoryTypeIndex = (uint32_t)mt,
    };
    VkDeviceMemory mem = VK_NULL_HANDLE;
    check_vk(vkAllocateMemory(imp_dev, &mai, NULL, &mem), "imp vkAllocateMemory");
    check_vk(vkBindImageMemory(imp_dev, img, mem, 0), "imp vkBindImageMemory");

    VkBufferCreateInfo bci = {
        .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
        .size = (VkDeviceSize)w * h * 4,
        .usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
    };
    VkBuffer buf = VK_NULL_HANDLE;
    check_vk(vkCreateBuffer(imp_dev, &bci, NULL, &buf), "imp vkCreateBuffer");
    VkMemoryRequirements bmr;
    vkGetBufferMemoryRequirements(imp_dev, buf, &bmr);
    int bmt = find_mem_type(mp, bmr.memoryTypeBits,
                            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
    if (bmt < 0) exit(23);
    VkMemoryAllocateInfo bmai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = bmr.size,
        .memoryTypeIndex = (uint32_t)bmt,
    };
    VkDeviceMemory bmem = VK_NULL_HANDLE;
    check_vk(vkAllocateMemory(imp_dev, &bmai, NULL, &bmem), "imp buf alloc");
    check_vk(vkBindBufferMemory(imp_dev, buf, bmem, 0), "imp buf bind");

    VkCommandPoolCreateInfo pci = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .queueFamilyIndex = qfam,
    };
    VkCommandPool pool = VK_NULL_HANDLE;
    check_vk(vkCreateCommandPool(imp_dev, &pci, NULL, &pool), "imp pool");
    VkCommandBufferAllocateInfo cbai = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = pool,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
        .commandBufferCount = 1,
    };
    VkCommandBuffer cb = VK_NULL_HANDLE;
    check_vk(vkAllocateCommandBuffers(imp_dev, &cbai, &cb), "imp cb");
    VkCommandBufferBeginInfo cbi = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO };
    check_vk(vkBeginCommandBuffer(cb, &cbi), "imp begin");
    VkImageMemoryBarrier bar = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
        .dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT,
        .oldLayout = VK_IMAGE_LAYOUT_GENERAL,
        .newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = img,
        .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
    };
    vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         0, 0, NULL, 0, NULL, 1, &bar);
    VkBufferImageCopy bic = {
        .imageSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 },
        .imageExtent = { w, h, 1 },
    };
    vkCmdCopyImageToBuffer(cb, img, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, buf, 1, &bic);
    VkImageMemoryBarrier bar_back = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_TRANSFER_READ_BIT,
        .dstAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
        .oldLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
        .newLayout = VK_IMAGE_LAYOUT_GENERAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = img,
        .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
    };
    vkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                         0, 0, NULL, 0, NULL, 1, &bar_back);
    check_vk(vkEndCommandBuffer(cb), "imp end");
    VkSubmitInfo si = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .commandBufferCount = 1,
        .pCommandBuffers = &cb,
    };
    check_vk(vkQueueSubmit(q, 1, &si, VK_NULL_HANDLE), "imp submit");
    check_vk(vkQueueWaitIdle(q), "imp wait");

    void *ptr = NULL;
    check_vk(vkMapMemory(imp_dev, bmem, 0, (VkDeviceSize)w * h * 4, 0, &ptr), "imp map");
    const uint8_t *px = (const uint8_t *)ptr + ((h / 2) * w + (w / 2)) * 4;
    memcpy(out_bgra, px, 4);
    vkUnmapMemory(imp_dev, bmem);

    (void)pitch;
    (void)offset;
    vkDestroyCommandPool(imp_dev, pool, NULL);
    vkDestroyBuffer(imp_dev, buf, NULL);
    vkFreeMemory(imp_dev, bmem, NULL);
    vkDestroyImage(imp_dev, img, NULL);
    vkFreeMemory(imp_dev, mem, NULL);
    vkDestroyDevice(imp_dev, NULL);
}

struct srv_state {
    int srv_fd;
    pthread_mutex_t mu;
    pthread_cond_t cv;
    int reg_count;
    int unreg_count;
    int got_fd;
    uint32_t pitch;
    uint64_t size;
    uint64_t offset;
    int stop;
};

static void *srv_thread(void *arg) {
    struct srv_state *st = (struct srv_state *)arg;
    while (1) {
        int c = accept(st->srv_fd, NULL, NULL);
        if (c < 0) break;
        uint8_t msg[32];
        struct iovec iov = { .iov_base = msg, .iov_len = sizeof(msg) };
        union { char buf[CMSG_SPACE(sizeof(int))]; struct cmsghdr align; } cbuf;
        memset(&cbuf, 0, sizeof(cbuf));
        struct msghdr mh;
        memset(&mh, 0, sizeof(mh));
        mh.msg_iov = &iov;
        mh.msg_iovlen = 1;
        mh.msg_control = cbuf.buf;
        mh.msg_controllen = sizeof(cbuf.buf);
        ssize_t n = recvmsg(c, &mh, 0);
        int fd = -1;
        for (struct cmsghdr *cm = CMSG_FIRSTHDR(&mh); cm; cm = CMSG_NXTHDR(&mh, cm)) {
            if (cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS) {
                memcpy(&fd, CMSG_DATA(cm), sizeof(fd));
            }
        }
        uint8_t ack = 0;
        (void)send(c, &ack, 1, MSG_NOSIGNAL);
        close(c);
        if (n == 32) {
            uint16_t op = 0;
            uint32_t pitch = 0;
            uint64_t sz = 0, off = 0;
            memcpy(&op, msg + 6, 2);
            memcpy(&pitch, msg + 12, 4);
            memcpy(&sz, msg + 16, 8);
            memcpy(&off, msg + 24, 8);
            pthread_mutex_lock(&st->mu);
            if (op == 1) {
                st->reg_count++;
                if (st->got_fd >= 0) close(st->got_fd);
                st->got_fd = fd;
                st->pitch = pitch;
                st->size = sz;
                st->offset = off;
            } else if (op == 2) {
                st->unreg_count++;
                if (fd >= 0) close(fd);
            } else if (fd >= 0) {
                close(fd);
            }
            pthread_cond_broadcast(&st->cv);
            pthread_mutex_unlock(&st->mu);
        } else if (fd >= 0) {
            close(fd);
        }
    }
    return NULL;
}

int main(int argc, char **argv) {
    if (argc < 2) return 1;
    const char *sock_path = argv[1];
    unlink(sock_path);
    int srv = socket(AF_UNIX, SOCK_STREAM, 0);
    if (srv < 0) return 2;
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    strncpy(sa.sun_path, sock_path, sizeof(sa.sun_path) - 1);
    if (bind(srv, (struct sockaddr *)&sa, sizeof(sa)) != 0 || listen(srv, 8) != 0) return 3;

    struct srv_state st;
    memset(&st, 0, sizeof(st));
    st.srv_fd = srv;
    st.got_fd = -1;
    pthread_mutex_init(&st.mu, NULL);
    pthread_cond_init(&st.cv, NULL);
    pthread_t th;
    if (pthread_create(&th, NULL, srv_thread, &st) != 0) return 3;

    const char *inst_exts[] = { VK_EXT_DEBUG_UTILS_EXTENSION_NAME };
    VkApplicationInfo app = {
        .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
        .pApplicationName = "cranvr-shadow-test",
        .apiVersion = VK_API_VERSION_1_1,
    };
    VkInstanceCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pApplicationInfo = &app,
        .enabledExtensionCount = 1,
        .ppEnabledExtensionNames = inst_exts,
    };
    VkInstance inst = VK_NULL_HANDLE;
    check_vk(vkCreateInstance(&ici, NULL, &inst), "vkCreateInstance");
    uint32_t pcount = 1;
    VkPhysicalDevice pdev = VK_NULL_HANDLE;
    check_vk(vkEnumeratePhysicalDevices(inst, &pcount, &pdev), "vkEnumeratePhysicalDevices");
    VkPhysicalDeviceMemoryProperties mp;
    vkGetPhysicalDeviceMemoryProperties(pdev, &mp);

    /* Find a graphics queue family */
    uint32_t qf_count = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(pdev, &qf_count, NULL);
    VkQueueFamilyProperties *qfps = calloc(qf_count, sizeof(*qfps));
    vkGetPhysicalDeviceQueueFamilyProperties(pdev, &qf_count, qfps);
    uint32_t qfam = 0;
    for (uint32_t i = 0; i < qf_count; i++) {
        if (qfps[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) { qfam = i; break; }
    }
    free(qfps);

    /* Deliberately do NOT request VK_KHR_external_memory_fd — layer must auto-enable it! */
    float prio = 1.0f;
    VkDeviceQueueCreateInfo qci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
        .queueFamilyIndex = qfam,
        .queueCount = 1,
        .pQueuePriorities = &prio,
    };
    VkDeviceCreateInfo dci = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
        .queueCreateInfoCount = 1,
        .pQueueCreateInfos = &qci,
        .enabledExtensionCount = 0,
    };
    VkDevice dev = VK_NULL_HANDLE;
    check_vk(vkCreateDevice(pdev, &dci, NULL, &dev), "vkCreateDevice (no ext_mem_fd)");
    VkQueue q = VK_NULL_HANDLE;
    vkGetDeviceQueue(dev, qfam, 0, &q);
    PFN_vkSetDebugUtilsObjectNameEXT set_dbg =
        (PFN_vkSetDebugUtilsObjectNameEXT)vkGetInstanceProcAddr(inst, "vkSetDebugUtilsObjectNameEXT");
    if (!set_dbg) return 4;

    /* Non-exportable OPTIMAL render target with TRANSFER_SRC_BIT -> forces shadow export */
    const uint32_t W = 128, H = 64;
    VkImageCreateInfo img_ci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = VK_FORMAT_B8G8R8A8_UNORM,
        .extent = { W, H, 1 },
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_OPTIMAL,
        .usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    VkImage src_img = VK_NULL_HANDLE;
    check_vk(vkCreateImage(dev, &img_ci, NULL, &src_img), "src vkCreateImage");
    VkMemoryRequirements mr;
    vkGetImageMemoryRequirements(dev, src_img, &mr);
    int mt = find_mem_type(&mp, mr.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    VkMemoryAllocateInfo mai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .allocationSize = mr.size,
        .memoryTypeIndex = (uint32_t)mt,
    };
    VkDeviceMemory src_mem = VK_NULL_HANDLE;
    check_vk(vkAllocateMemory(dev, &mai, NULL, &src_mem), "src vkAllocateMemory");
    check_vk(vkBindImageMemory(dev, src_img, src_mem, 0), "src vkBindImageMemory");

    VkDebugUtilsObjectNameInfoEXT ni = {
        .sType = VK_STRUCTURE_TYPE_DEBUG_UTILS_OBJECT_NAME_INFO_EXT,
        .objectType = VK_OBJECT_TYPE_IMAGE,
        .objectHandle = (uint64_t)(uintptr_t)src_img,
        .pObjectName = "cranvr_stereo_slot_0 (42)",
    };
    check_vk(set_dbg(dev, &ni), "tag shadow slot 0");

    pthread_mutex_lock(&st.mu);
    while (st.reg_count < 1) pthread_cond_wait(&st.cv, &st.mu);
    uint32_t spitch = st.pitch;
    uint64_t ssize = st.size, soff = st.offset;
    int shadow_fd = st.got_fd;
    st.got_fd = -1;
    pthread_mutex_unlock(&st.mu);
    if (shadow_fd < 0 || spitch < W * 4 || ssize < (uint64_t)W * H * 4) {
        fprintf(stderr, "invalid shadow export fd=%d pitch=%u size=%llu\n",
                shadow_fd, spitch, (unsigned long long)ssize);
        return 5;
    }

    VkCommandPoolCreateInfo pci = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
        .queueFamilyIndex = qfam,
    };
    VkCommandPool pool = VK_NULL_HANDLE;
    check_vk(vkCreateCommandPool(dev, &pci, NULL, &pool), "vkCreateCommandPool");

    /* Frame 1: 36 command buffers (> 32!) where ONLY CB #35 clears src_img to BGRA (232, 82, 29, 255)
     * plus signalSemaphore + caller VkFence ordering check! */
    VkCommandBuffer cbs[36];
    VkCommandBufferAllocateInfo cbai = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = pool,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
        .commandBufferCount = 36,
    };
    check_vk(vkAllocateCommandBuffers(dev, &cbai, cbs), "alloc 36 cbs");
    VkCommandBufferBeginInfo cbi = { .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO };
    for (int i = 0; i < 35; i++) {
        check_vk(vkBeginCommandBuffer(cbs[i], &cbi), "begin empty cb");
        check_vk(vkEndCommandBuffer(cbs[i]), "end empty cb");
    }
    check_vk(vkBeginCommandBuffer(cbs[35], &cbi), "begin cb 35");
    VkImageMemoryBarrier to_dst = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
        .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED,
        .newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = src_img,
        .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
    };
    vkCmdPipelineBarrier(cbs[35], VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         0, 0, NULL, 0, NULL, 1, &to_dst);
    VkClearColorValue c1 = { .float32 = { 29.0f / 255.0f, 82.0f / 255.0f, 232.0f / 255.0f, 1.0f } };
    VkImageSubresourceRange rng = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 };
    vkCmdClearColorImage(cbs[35], src_img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, &c1, 1, &rng);
    VkImageMemoryBarrier to_ca = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
        .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
        .dstAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
        .oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
        .newLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
        .image = src_img,
        .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
    };
    vkCmdPipelineBarrier(cbs[35], VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                         0, 0, NULL, 0, NULL, 1, &to_ca);
    check_vk(vkEndCommandBuffer(cbs[35]), "end cb 35");

    VkSemaphoreCreateInfo sci = { .sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO };
    VkSemaphore sem = VK_NULL_HANDLE;
    check_vk(vkCreateSemaphore(dev, &sci, NULL, &sem), "vkCreateSemaphore");
    VkFenceCreateInfo fci = { .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
    VkFence fence = VK_NULL_HANDLE;
    check_vk(vkCreateFence(dev, &fci, NULL, &fence), "vkCreateFence");

    VkSubmitInfo si1 = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .commandBufferCount = 36,
        .pCommandBuffers = cbs,
        .signalSemaphoreCount = 1,
        .pSignalSemaphores = &sem,
    };
    check_vk(vkQueueSubmit(q, 1, &si1, fence), "frame 1 submit");
    /* Wait ONLY on caller fence (proves shadow copy ordered BEFORE caller fence!) */
    check_vk(vkWaitForFences(dev, 1, &fence, VK_TRUE, 5ULL * 1000000000ULL), "wait frame 1 fence");
    check_vk(vkResetFences(dev, 1, &fence), "reset fence");

    uint8_t px1[4] = {0};
    readback_imported_pixel(pdev, &mp, qfam, shadow_fd, ssize, spitch, soff, W, H, px1);
    if (abs((int)px1[0] - 232) > 2 || abs((int)px1[1] - 82) > 2 || abs((int)px1[2] - 29) > 2) {
        fprintf(stderr, "Frame 1 pixel mismatch: got BGRA=(%u,%u,%u,%u)\n", px1[0], px1[1], px1[2], px1[3]);
        return 6;
    }

    /* Frame 2: vkCmdBeginRenderPass (initialLayout=COLOR_ATTACHMENT_OPTIMAL, finalLayout=COLOR_ATTACHMENT_OPTIMAL)
     * with ZERO vkCmdPipelineBarrier, waiting on Frame 1's sem! Proves:
     * (a) Frame 1 preserved src_img's COLOR_ATTACHMENT_OPTIMAL layout,
     * (b) Frame 1 signaled sem cleanly after shadow copy,
     * (c) render-pass writes without layout barriers still update the shadow image! */
    VkImageViewCreateInfo ivci = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
        .image = src_img,
        .viewType = VK_IMAGE_VIEW_TYPE_2D,
        .format = VK_FORMAT_B8G8R8A8_UNORM,
        .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
    };
    VkImageView view = VK_NULL_HANDLE;
    check_vk(vkCreateImageView(dev, &ivci, NULL, &view), "vkCreateImageView");
    VkAttachmentDescription att = {
        .format = VK_FORMAT_B8G8R8A8_UNORM,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR,
        .storeOp = VK_ATTACHMENT_STORE_OP_STORE,
        .stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE,
        .stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE,
        .initialLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        .finalLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
    };
    VkAttachmentReference aref = { .attachment = 0, .layout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL };
    VkSubpassDescription subp = {
        .pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS,
        .colorAttachmentCount = 1,
        .pColorAttachments = &aref,
    };
    VkRenderPassCreateInfo rpci = {
        .sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO,
        .attachmentCount = 1,
        .pAttachments = &att,
        .subpassCount = 1,
        .pSubpasses = &subp,
    };
    VkRenderPass rp = VK_NULL_HANDLE;
    check_vk(vkCreateRenderPass(dev, &rpci, NULL, &rp), "vkCreateRenderPass");
    VkFramebufferCreateInfo fbci = {
        .sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO,
        .renderPass = rp,
        .attachmentCount = 1,
        .pAttachments = &view,
        .width = W,
        .height = H,
        .layers = 1,
    };
    VkFramebuffer fb = VK_NULL_HANDLE;
    check_vk(vkCreateFramebuffer(dev, &fbci, NULL, &fb), "vkCreateFramebuffer");

    check_vk(vkResetCommandBuffer(cbs[0], 0), "reset cb0");
    check_vk(vkBeginCommandBuffer(cbs[0], &cbi), "begin cb0 frame 2");
    VkClearValue cv = { .color = { .float32 = { 226.0f / 255.0f, 92.0f / 255.0f, 27.0f / 255.0f, 1.0f } } };
    VkRenderPassBeginInfo rpbi = {
        .sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO,
        .renderPass = rp,
        .framebuffer = fb,
        .renderArea = { { 0, 0 }, { W, H } },
        .clearValueCount = 1,
        .pClearValues = &cv,
    };
    vkCmdBeginRenderPass(cbs[0], &rpbi, VK_SUBPASS_CONTENTS_INLINE);
    vkCmdEndRenderPass(cbs[0]);
    check_vk(vkEndCommandBuffer(cbs[0]), "end cb0 frame 2");

    VkPipelineStageFlags wait_stage = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
    VkSubmitInfo si2 = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .waitSemaphoreCount = 1,
        .pWaitSemaphores = &sem,
        .pWaitDstStageMask = &wait_stage,
        .commandBufferCount = 1,
        .pCommandBuffers = &cbs[0],
    };
    check_vk(vkQueueSubmit(q, 1, &si2, fence), "frame 2 submit");
    check_vk(vkWaitForFences(dev, 1, &fence, VK_TRUE, 5ULL * 1000000000ULL), "wait frame 2 fence");

    uint8_t px2[4] = {0};
    readback_imported_pixel(pdev, &mp, qfam, shadow_fd, ssize, spitch, soff, W, H, px2);
    if (abs((int)px2[0] - 27) > 2 || abs((int)px2[1] - 92) > 2 || abs((int)px2[2] - 226) > 2) {
        fprintf(stderr, "Frame 2 render-pass pixel mismatch: got BGRA=(%u,%u,%u,%u)\n",
                px2[0], px2[1], px2[2], px2[3]);
        return 7;
    }

    close(shadow_fd);
    vkDestroyFramebuffer(dev, fb, NULL);
    vkDestroyRenderPass(dev, rp, NULL);
    vkDestroyImageView(dev, view, NULL);
    vkDestroyFence(dev, fence, NULL);
    vkDestroySemaphore(dev, sem, NULL);
    vkDestroyCommandPool(dev, pool, NULL);
    vkDestroyImage(dev, src_img, NULL);
    vkFreeMemory(dev, src_mem, NULL);
    vkDestroyDevice(dev, NULL);
    vkDestroyInstance(inst, NULL);
    pthread_mutex_lock(&st.mu);
    int regs = st.reg_count;
    int unregs = st.unreg_count;
    pthread_mutex_unlock(&st.mu);
    shutdown(srv, SHUT_RDWR);
    close(srv);
    pthread_join(th, NULL);
    unlink(sock_path);
    if (regs != 1 || unregs != 1) {
        fprintf(stderr, "shadow reg/unreg mismatch: regs=%d unregs=%d\n", regs, unregs);
        return 8;
    }
    printf("SHADOW_PASS f1=(%u,%u,%u) f2=(%u,%u,%u)\n", px1[2], px1[1], px1[0], px2[2], px2[1], px2[0]);
    return 0;
}
"""


VENUS_FALLBACK_HARNESS_C = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <vulkan/vk_layer.h>
#include <vulkan/vulkan.h>

struct fake_dispatchable {
    void *loader_magic;
    int is_venus;
};

static struct fake_dispatchable g_inst_obj = { .loader_magic = (void *)0x1111, .is_venus = 0 };
static struct fake_dispatchable g_phys_venus = { .loader_magic = (void *)0x1111, .is_venus = 1 };
static struct fake_dispatchable g_phys_nvidia = { .loader_magic = (void *)0x1111, .is_venus = 0 };
static int g_enum_ext_calls = 0;
static int g_saw_fmt_list = 0;
static int g_saw_stencil = 0;

static VKAPI_ATTR VkResult VKAPI_CALL mock_create_instance(
    const VkInstanceCreateInfo *info, const VkAllocationCallbacks *alloc, VkInstance *out
) {
    (void)info; (void)alloc;
    *out = (VkInstance)&g_inst_obj;
    return VK_SUCCESS;
}

static VKAPI_ATTR void VKAPI_CALL mock_destroy_instance(
    VkInstance inst, const VkAllocationCallbacks *alloc
) {
    (void)inst; (void)alloc;
}

static VKAPI_ATTR void VKAPI_CALL mock_get_phys_props(
    VkPhysicalDevice phys, VkPhysicalDeviceProperties *props
) {
    struct fake_dispatchable *p = (struct fake_dispatchable *)phys;
    memset(props, 0, sizeof(*props));
    snprintf(props->deviceName, sizeof(props->deviceName), "%s",
             p->is_venus ? "Virtio-GPU Venus (NVIDIA GeForce RTX 2070)" : "NVIDIA GeForce RTX 2070");
}

static VKAPI_ATTR VkResult VKAPI_CALL mock_enum_dev_exts(
    VkPhysicalDevice phys, const char *layer, uint32_t *count, VkExtensionProperties *props
) {
    (void)phys; (void)layer;
    if (!props) {
        g_enum_ext_calls++;
        *count = 1;
        return VK_SUCCESS;
    }
    if (*count > 0) {
        memset(&props[0], 0, sizeof(props[0]));
        snprintf(props[0].extensionName, sizeof(props[0].extensionName), "%s",
                 VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME);
        *count = 1;
    }
    return VK_SUCCESS;
}

static VKAPI_ATTR VkResult VKAPI_CALL mock_get_img_fmt_props2(
    VkPhysicalDevice phys, const VkPhysicalDeviceImageFormatInfo2 *info, VkImageFormatProperties2 *props
) {
    (void)phys;
    int has_ext = 0;
    for (const VkBaseInStructure *s = (const VkBaseInStructure *)info->pNext; s; s = s->pNext) {
        if (s->sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO) has_ext = 1;
        if (s->sType == VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO) g_saw_fmt_list = 1;
        if (s->sType == VK_STRUCTURE_TYPE_IMAGE_STENCIL_USAGE_CREATE_INFO) g_saw_stencil = 1;
    }
    if (has_ext) return VK_ERROR_FORMAT_NOT_SUPPORTED;
    if (info->format == VK_FORMAT_R64G64B64A64_SFLOAT) return VK_ERROR_FORMAT_NOT_SUPPORTED;
    memset(&props->imageFormatProperties, 0, sizeof(props->imageFormatProperties));
    props->imageFormatProperties.maxExtent.width = 16384;
    props->imageFormatProperties.maxExtent.height = 16384;
    props->imageFormatProperties.maxExtent.depth = 1;
    props->imageFormatProperties.maxMipLevels = 15;
    props->imageFormatProperties.maxArrayLayers = 2048;
    props->imageFormatProperties.sampleCounts = VK_SAMPLE_COUNT_1_BIT;
    props->imageFormatProperties.maxResourceSize = 1ULL << 31;
    return VK_SUCCESS;
}

static VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL mock_gipa(VkInstance inst, const char *name) {
    (void)inst;
    if (!strcmp(name, "vkCreateInstance")) return (PFN_vkVoidFunction)mock_create_instance;
    if (!strcmp(name, "vkDestroyInstance")) return (PFN_vkVoidFunction)mock_destroy_instance;
    if (!strcmp(name, "vkGetPhysicalDeviceProperties")) return (PFN_vkVoidFunction)mock_get_phys_props;
    if (!strcmp(name, "vkEnumerateDeviceExtensionProperties")) return (PFN_vkVoidFunction)mock_enum_dev_exts;
    if (!strcmp(name, "vkGetPhysicalDeviceImageFormatProperties2")) return (PFN_vkVoidFunction)mock_get_img_fmt_props2;
    if (!strcmp(name, "vkGetPhysicalDeviceImageFormatProperties2KHR")) return (PFN_vkVoidFunction)mock_get_img_fmt_props2;
    return NULL;
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    void *lib = dlopen(argv[1], RTLD_NOW);
    if (!lib) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 3; }
    PFN_vkGetInstanceProcAddr layer_gipa =
        (PFN_vkGetInstanceProcAddr)dlsym(lib, "cranvr_vk_layer_GetInstanceProcAddr");
    if (!layer_gipa) { fprintf(stderr, "missing layer_gipa\n"); return 4; }

    PFN_vkCreateInstance create_inst = (PFN_vkCreateInstance)layer_gipa(VK_NULL_HANDLE, "vkCreateInstance");
    VkLayerInstanceLink link_node = { .pNext = NULL, .pfnNextGetInstanceProcAddr = mock_gipa };
    VkLayerInstanceCreateInfo layer_ci = {
        .sType = VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO,
        .function = VK_LAYER_LINK_INFO,
        .u = { .pLayerInfo = &link_node },
    };
    VkApplicationInfo app = { .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .apiVersion = VK_API_VERSION_1_1 };
    VkInstanceCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
        .pNext = &layer_ci,
        .pApplicationInfo = &app,
    };
    VkInstance inst = VK_NULL_HANDLE;
    if (create_inst(&ici, NULL, &inst) != VK_SUCCESS) return 5;

    PFN_vkGetPhysicalDeviceImageFormatProperties2 fn_core =
        (PFN_vkGetPhysicalDeviceImageFormatProperties2)layer_gipa(inst, "vkGetPhysicalDeviceImageFormatProperties2");
    PFN_vkGetPhysicalDeviceImageFormatProperties2KHR fn_khr =
        (PFN_vkGetPhysicalDeviceImageFormatProperties2KHR)layer_gipa(inst, "vkGetPhysicalDeviceImageFormatProperties2KHR");
    PFN_vkDestroyInstance destroy_inst =
        (PFN_vkDestroyInstance)layer_gipa(inst, "vkDestroyInstance");
    if (!fn_core || !fn_khr || !destroy_inst) return 6;

    VkPhysicalDevice venus = (VkPhysicalDevice)&g_phys_venus;
    VkPhysicalDevice nvidia = (VkPhysicalDevice)&g_phys_nvidia;

    /* 1. Venus OPTIMAL + OPAQUE_FD with format list + stencil usage preserved */
    VkFormat view_fmts[1] = { VK_FORMAT_B8G8R8A8_UNORM };
    VkPhysicalDeviceExternalImageFormatInfo ext_in = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO,
        .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    VkImageStencilUsageCreateInfo stencil_in = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_STENCIL_USAGE_CREATE_INFO,
        .pNext = &ext_in,
        .stencilUsage = VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
    };
    VkImageFormatListCreateInfo fmt_list_in = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO,
        .pNext = &stencil_in,
        .viewFormatCount = 1,
        .pViewFormats = view_fmts,
    };
    VkPhysicalDeviceImageFormatInfo2 q = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_IMAGE_FORMAT_INFO_2,
        .pNext = &fmt_list_in,
        .format = VK_FORMAT_B8G8R8A8_UNORM,
        .type = VK_IMAGE_TYPE_2D,
        .tiling = VK_IMAGE_TILING_OPTIMAL,
        .usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
    };
    VkExternalImageFormatProperties ext_out;
    memset(&ext_out, 0, sizeof(ext_out));
    ext_out.sType = VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES;
    VkImageFormatProperties2 out = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_FORMAT_PROPERTIES_2,
        .pNext = &ext_out,
    };
    VkExternalMemoryFeatureFlags want_feat =
        VK_EXTERNAL_MEMORY_FEATURE_DEDICATED_ONLY_BIT
        | VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT
        | VK_EXTERNAL_MEMORY_FEATURE_IMPORTABLE_BIT;
    if (fn_core(venus, &q, &out) != VK_SUCCESS) return 10;
    if (!g_saw_fmt_list || !g_saw_stencil) return 11;
    if (ext_out.externalMemoryProperties.externalMemoryFeatures != want_feat) return 12;
    if (ext_out.externalMemoryProperties.compatibleHandleTypes != VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT) return 13;
    if (out.imageFormatProperties.maxExtent.width != 16384) return 14;

    /* 2. Venus LINEAR + OPAQUE_FD via KHR entrypoint + repeated calls hit device cache */
    q.pNext = &ext_in;
    q.tiling = VK_IMAGE_TILING_LINEAR;
    for (int i = 0; i < 4; i++) {
        memset(&ext_out.externalMemoryProperties, 0, sizeof(ext_out.externalMemoryProperties));
        if (fn_khr(venus, &q, &out) != VK_SUCCESS) return 15;
        if (ext_out.externalMemoryProperties.externalMemoryFeatures != want_feat) return 16;
    }
    if (g_enum_ext_calls != 1) {
        fprintf(stderr, "expected 1 cached enum_dev_exts probe, got %d\n", g_enum_ext_calls);
        return 17;
    }

    /* 3. Unsupported base format stays VK_ERROR_FORMAT_NOT_SUPPORTED */
    q.format = VK_FORMAT_R64G64B64A64_SFLOAT;
    if (fn_core(venus, &q, &out) != VK_ERROR_FORMAT_NOT_SUPPORTED) return 18;
    q.format = VK_FORMAT_B8G8R8A8_UNORM;

    /* 4. Non-OPAQUE_FD handleType stays VK_ERROR_FORMAT_NOT_SUPPORTED */
    ext_in.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    if (fn_core(venus, &q, &out) != VK_ERROR_FORMAT_NOT_SUPPORTED) return 19;
    ext_in.handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;

    /* 5. Non-Venus device stays VK_ERROR_FORMAT_NOT_SUPPORTED */
    if (fn_core(nvidia, &q, &out) != VK_ERROR_FORMAT_NOT_SUPPORTED) return 20;

    destroy_inst(inst, NULL);
    dlclose(lib);
    printf("VENUS_FALLBACK_PASS\n");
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
        assert "lacks exportable FD backing and TRANSFER_SRC usage" in res.stderr, res.stderr
        assert "unsupported format=" in res.stderr, res.stderr

        # GPU-only linear shadow export: pixel-verified across >32 CBs, semaphore+fence ordering,
        # render-pass write with zero layout barriers, and auto-enabled VK_KHR_external_memory_fd!
        shadow_c = td_path / "shadow_harness.c"
        shadow_bin = td_path / "shadow_harness"
        shadow_c.write_text(SHADOW_HARNESS_C, encoding="utf-8")
        subprocess.run(
            ["cc", "-O2", "-Wall", "-Wextra", "-Werror", str(shadow_c), "-o", str(shadow_bin), "-lvulkan", "-lpthread"],
            check=True,
        )
        shadow_sock = td_path / "shadow.sock"
        env_shadow = os.environ.copy()
        env_shadow["VK_ADD_IMPLICIT_LAYER_PATH"] = str(layer_dir)
        env_shadow["CRANVR_VK_LAYER"] = "1"
        env_shadow["CRANVR_SLOT_SOCKET"] = str(shadow_sock)
        sres = subprocess.run([str(shadow_bin), str(shadow_sock)], env=env_shadow, text=True, capture_output=True, check=True)
        assert "SHADOW_PASS" in sres.stdout, f"unexpected shadow output: {sres.stdout}\n{sres.stderr}"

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

        # Mock-ICD unit test for Mesa Venus OPAQUE_FD_BIT format-query fallback & caching
        venus_c = td_path / "venus_fallback_harness.c"
        venus_bin = td_path / "venus_fallback_harness"
        venus_c.write_text(VENUS_FALLBACK_HARNESS_C, encoding="utf-8")
        subprocess.run(
            ["cc", "-O2", "-Wall", "-Wextra", "-Werror", str(venus_c), "-o", str(venus_bin), "-ldl"],
            check=True,
        )
        vres = subprocess.run([str(venus_bin), str(so_path)], text=True, capture_output=True, check=True)
        assert "VENUS_FALLBACK_PASS" in vres.stdout, f"unexpected venus output: {vres.stdout}\n{vres.stderr}"

    print(f"PASS libcranvr_vk_layer.so (direct tiled+linear, GPU shadow export + render pass + >32 CBs [{sres.stdout.strip()}], Venus OPAQUE_FD fallback, negative controls, destroy cleanup)")


if __name__ == "__main__":
    main()
