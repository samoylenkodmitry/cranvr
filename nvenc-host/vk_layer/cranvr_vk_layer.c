/*
 * Vulkan implicit layer exporting tagged DXVK/Vulkan stereo VR swapchain images
 * (`cranvr_stereo_slot_<0..7>`) zero-copy to `cranvr-nvenc-host`'s SlotReceiver
 * over UNIX socket `SCM_RIGHTS` (`CRANVR_SLOT_SOCKET`).
 *
 * Export modes:
 * 1. Direct zero-copy export when the tagged VkImage and its bound VkDeviceMemory
 *    both advertise `OPAQUE_FD_BIT` or `DMA_BUF_BIT_EXT` (native NVIDIA/AMD Linux).
 * 2. GPU-only linear shadow export when the tagged VkImage lacks direct exportable
 *    backing (e.g. Mesa Venus where `VK_IMAGE_TILING_OPTIMAL` cannot be exported):
 *    requires `VK_IMAGE_USAGE_TRANSFER_SRC_BIT` and a supported 32bpp BGRA8/RGBA8
 *    format, allocates one dedicated `DEVICE_LOCAL` `VK_IMAGE_TILING_LINEAR`
 *    `OPAQUE_FD_BIT` image per slot, and appends a GPU-side `vkCmdCopyImage` to
 *    each dirty submit inside `vkQueueSubmit*`, preserving source image layouts,
 *    semaphore ordering, and caller fence completion order with zero CPU readback.
 *
 * When `CRANVR_SLOT_SOCKET` is unset or empty, the layer is a transparent pass-through
 * with zero socket I/O and zero overhead on unrelated Vulkan applications.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#include <vulkan/vk_layer.h>

#define CRANVR_SLOT_MAGIC       0x4356534Cu
#define CRANVR_SLOT_VERSION     1u
#define CRANVR_SLOT_MSG_LEN     32u
#define CRANVR_SLOT_OP_REGISTER 1u
#define CRANVR_SLOT_OP_UNREG    2u
#define CRANVR_SLOT_STATUS_OK   0u
#define CRANVR_MAX_SLOTS        8u
#define CRANVR_IMG_BUCKETS      256u
#define CRANVR_VIEW_BUCKETS     256u
#define CRANVR_CMD_BUCKETS      128u
#define CRANVR_SHADOW_RING      16u

#define CRANVR_TAG_PREFIX "cranvr_stereo_slot_"

struct tracked_mem {
    VkDeviceMemory mem;
    uint64_t size;
    VkExternalMemoryHandleTypeFlags export_types;
    int32_t registered_slot;
    struct tracked_mem *next;
};

struct tracked_img {
    VkImage img;
    VkFormat format;
    uint32_t width;
    uint32_t height;
    VkImageTiling tiling;
    VkImageUsageFlags usage;
    VkExternalMemoryHandleTypeFlags export_types;
    VkDeviceMemory bound_mem;
    uint64_t bind_offset;
    bool bound;
    int32_t pending_slot;
    int32_t registered_slot;
    VkImageLayout current_layout;
    bool uses_shadow;
    VkImage shadow_img;
    VkDeviceMemory shadow_mem;
    VkImageLayout shadow_layout;
    struct tracked_img *next;
};

struct tracked_view {
    VkImageView view;
    VkImage img;
    struct tracked_view *next;
};

struct tracked_fb {
    VkFramebuffer fb;
    uint32_t count;
    VkImage *imgs;
    struct tracked_fb *next;
};

struct tracked_rp {
    VkRenderPass rp;
    uint32_t count;
    VkImageLayout *final_layouts;
    struct tracked_rp *next;
};

struct tracked_cmd {
    VkCommandBuffer cmd;
    VkCommandPool pool;
    uint32_t dirty_slot_mask;
    VkImage slot_img[CRANVR_MAX_SLOTS];
    VkImageLayout slot_layout[CRANVR_MAX_SLOTS];
    bool slot_layout_valid[CRANVR_MAX_SLOTS];
    struct tracked_cmd *next;
};

struct queue_rec {
    VkQueue queue;
    uint32_t family;
    struct queue_rec *next;
};

struct shadow_pool {
    uint32_t family;
    VkCommandPool pool;
    VkCommandBuffer cmds[CRANVR_SHADOW_RING];
    VkFence fences[CRANVR_SHADOW_RING];
    bool armed[CRANVR_SHADOW_RING];
    bool unusable[CRANVR_SHADOW_RING];
    uint32_t cursor;
    struct shadow_pool *next;
};

#define MAX_CACHED_PHYS 8

struct inst_dispatch {
    void *key;
    VkInstance instance;
    uint32_t api_version;
    bool debug_utils_enabled;
    bool ext_mem_caps_enabled;
    PFN_vkGetInstanceProcAddr gipa;
    PFN_vkDestroyInstance destroy_instance;
    PFN_vkGetPhysicalDeviceProperties get_phys_props;
    PFN_vkGetPhysicalDeviceMemoryProperties get_mem_props;
    PFN_vkGetPhysicalDeviceImageFormatProperties2 get_img_fmt_props2;
    PFN_vkGetPhysicalDeviceImageFormatProperties2KHR get_img_fmt_props2_khr;
    PFN_vkEnumerateDeviceExtensionProperties enum_dev_exts;
    PFN_vkSetDebugUtilsObjectNameEXT set_debug_name;
    VkPhysicalDevice venus_cache_phys[MAX_CACHED_PHYS];
    uint8_t venus_cache_val[MAX_CACHED_PHYS]; /* 1 = no, 2 = yes */
    uint32_t venus_cache_count;
    struct inst_dispatch *next;
};

struct dev_dispatch {
    void *key;
    VkDevice dev;
    struct inst_dispatch *inst;
    VkPhysicalDeviceMemoryProperties mem_props;
    PFN_vkGetDeviceProcAddr gdpa;
    PFN_vkDestroyDevice destroy_device;
    PFN_vkDeviceWaitIdle dev_wait_idle;
    PFN_vkGetDeviceQueue get_dev_queue;
    PFN_vkGetDeviceQueue2 get_dev_queue2;
    PFN_vkCreateImage create_image;
    PFN_vkDestroyImage destroy_image;
    PFN_vkGetImageMemoryRequirements get_img_reqs;
    PFN_vkAllocateMemory alloc_mem;
    PFN_vkFreeMemory free_mem;
    PFN_vkBindImageMemory bind_img_mem;
    PFN_vkBindImageMemory2 bind_img_mem2;
    PFN_vkBindImageMemory2KHR bind_img_mem2_khr;
    PFN_vkGetImageSubresourceLayout get_img_layout;
    PFN_vkGetMemoryFdKHR get_mem_fd;
    PFN_vkSetDebugUtilsObjectNameEXT set_debug_name;
    PFN_vkCreateImageView create_img_view;
    PFN_vkDestroyImageView destroy_img_view;
    PFN_vkCreateFramebuffer create_fb;
    PFN_vkDestroyFramebuffer destroy_fb;
    PFN_vkCreateRenderPass create_rp;
    PFN_vkCreateRenderPass2 create_rp2;
    PFN_vkCreateRenderPass2KHR create_rp2_khr;
    PFN_vkDestroyRenderPass destroy_rp;
    PFN_vkCreateCommandPool create_cmd_pool;
    PFN_vkDestroyCommandPool destroy_cmd_pool;
    PFN_vkResetCommandPool reset_cmd_pool;
    PFN_vkAllocateCommandBuffers alloc_cmd_bufs;
    PFN_vkFreeCommandBuffers free_cmd_bufs;
    PFN_vkResetCommandBuffer reset_cmd_buf;
    PFN_vkBeginCommandBuffer begin_cmd_buf;
    PFN_vkEndCommandBuffer end_cmd_buf;
    PFN_vkCmdBeginRenderPass cmd_begin_rp;
    PFN_vkCmdBeginRenderPass2 cmd_begin_rp2;
    PFN_vkCmdBeginRenderPass2KHR cmd_begin_rp2_khr;
    PFN_vkCmdBeginRendering cmd_begin_rendering;
    PFN_vkCmdBeginRenderingKHR cmd_begin_rendering_khr;
    PFN_vkCmdPipelineBarrier cmd_pipeline_barrier;
    PFN_vkCmdPipelineBarrier2 cmd_pipeline_barrier2;
    PFN_vkCmdPipelineBarrier2KHR cmd_pipeline_barrier2_khr;
    PFN_vkCmdCopyImage cmd_copy_image;
    PFN_vkCmdCopyImage2 cmd_copy_image2;
    PFN_vkCmdCopyImage2KHR cmd_copy_image2_khr;
    PFN_vkCmdBlitImage cmd_blit_image;
    PFN_vkCmdBlitImage2 cmd_blit_image2;
    PFN_vkCmdBlitImage2KHR cmd_blit_image2_khr;
    PFN_vkCmdCopyBufferToImage cmd_copy_buf_to_img;
    PFN_vkCmdCopyBufferToImage2 cmd_copy_buf_to_img2;
    PFN_vkCmdCopyBufferToImage2KHR cmd_copy_buf_to_img2_khr;
    PFN_vkCmdClearColorImage cmd_clear_color_img;
    PFN_vkCreateFence create_fence;
    PFN_vkDestroyFence destroy_fence;
    PFN_vkGetFenceStatus get_fence_status;
    PFN_vkResetFences reset_fences;
    PFN_vkQueueSubmit queue_submit;
    PFN_vkQueueSubmit2 queue_submit2;
    PFN_vkQueueSubmit2KHR queue_submit2_khr;

    /* Lock hierarchy: slot_io_mu -> shadow_submit_mu -> mu */
    pthread_mutex_t slot_io_mu;
    pthread_mutex_t shadow_submit_mu;
    pthread_mutex_t mu;
    struct tracked_mem *mems;
    struct tracked_img *img_buckets[CRANVR_IMG_BUCKETS];
    struct tracked_view *view_buckets[CRANVR_VIEW_BUCKETS];
    struct tracked_fb *fbs;
    struct tracked_rp *rps;
    struct tracked_cmd *cmd_buckets[CRANVR_CMD_BUCKETS];
    struct queue_rec *queues;
    struct tracked_img *shadow_slots[CRANVR_MAX_SLOTS];
    _Atomic uint32_t shadow_active_count;
    struct shadow_pool *shadow_pools;
    struct dev_dispatch *next;
};

static pthread_mutex_t g_tables_mu = PTHREAD_MUTEX_INITIALIZER;
static struct inst_dispatch *g_insts = NULL;
static struct dev_dispatch *g_devs = NULL;

static void *dispatch_key(void *handle) {
    void *key = NULL;
    memcpy(&key, handle, sizeof(key));
    return key;
}

static uint32_t hash_u64(uint64_t x) {
    x ^= x >> 33;
    x *= 0xff51afd7ed558ccdULL;
    x ^= x >> 33;
    return (uint32_t)x;
}

static struct inst_dispatch *find_inst(void *handle, bool remove_entry) {
    if (!handle) return NULL;
    void *key = dispatch_key(handle);
    pthread_mutex_lock(&g_tables_mu);
    struct inst_dispatch **p = &g_insts;
    while (*p && (*p)->key != key) p = &(*p)->next;
    struct inst_dispatch *found = *p;
    if (found && remove_entry) *p = found->next;
    pthread_mutex_unlock(&g_tables_mu);
    return found;
}

static struct dev_dispatch *find_dev(void *handle, bool remove_entry) {
    if (!handle) return NULL;
    void *key = dispatch_key(handle);
    pthread_mutex_lock(&g_tables_mu);
    struct dev_dispatch **p = &g_devs;
    while (*p && (*p)->key != key) p = &(*p)->next;
    struct dev_dispatch *found = *p;
    if (found && remove_entry) *p = found->next;
    pthread_mutex_unlock(&g_tables_mu);
    return found;
}

static const char *slot_socket_path(void) {
    const char *p = getenv("CRANVR_SLOT_SOCKET");
    return (p && p[0] != '\0') ? p : NULL;
}

static VkFormat linear_copy_format(VkFormat fmt) {
    switch (fmt) {
    case VK_FORMAT_B8G8R8A8_UNORM:
    case VK_FORMAT_B8G8R8A8_SRGB:
        return VK_FORMAT_B8G8R8A8_UNORM;
    case VK_FORMAT_R8G8B8A8_UNORM:
    case VK_FORMAT_R8G8B8A8_SRGB:
        return VK_FORMAT_R8G8B8A8_UNORM;
    default:
        return VK_FORMAT_UNDEFINED;
    }
}

static int find_mem_type(const VkPhysicalDeviceMemoryProperties *mp, uint32_t bits,
                         VkMemoryPropertyFlags req) {
    for (uint32_t i = 0; i < mp->memoryTypeCount; i++) {
        if ((bits & (1u << i)) && (mp->memoryTypes[i].propertyFlags & req) == req) {
            return (int)i;
        }
    }
    return -1;
}

static void put_le16(uint8_t *dst, uint16_t v) {
    dst[0] = (uint8_t)(v & 0xFFu);
    dst[1] = (uint8_t)((v >> 8) & 0xFFu);
}

static void put_le32(uint8_t *dst, uint32_t v) {
    dst[0] = (uint8_t)(v & 0xFFu);
    dst[1] = (uint8_t)((v >> 8) & 0xFFu);
    dst[2] = (uint8_t)((v >> 16) & 0xFFu);
    dst[3] = (uint8_t)((v >> 24) & 0xFFu);
}

static void put_le64(uint8_t *dst, uint64_t v) {
    put_le32(dst, (uint32_t)(v & 0xFFFFFFFFu));
    put_le32(dst + 4, (uint32_t)(v >> 32));
}

static void encode_slot_msg(uint8_t out[CRANVR_SLOT_MSG_LEN], uint16_t op,
                            uint32_t slot_id, uint32_t pitch,
                            uint64_t mem_size, uint64_t offset) {
    memset(out, 0, CRANVR_SLOT_MSG_LEN);
    put_le32(out + 0, CRANVR_SLOT_MAGIC);
    put_le16(out + 4, CRANVR_SLOT_VERSION);
    put_le16(out + 6, op);
    put_le32(out + 8, slot_id);
    put_le32(out + 12, pitch);
    put_le64(out + 16, mem_size);
    put_le64(out + 24, offset);
}

static int connect_slot_socket(const char *path, bool retry_transient) {
    size_t plen = strlen(path);
    struct sockaddr_un sa;
    if (plen == 0 || plen >= sizeof(sa.sun_path)) return -1;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, path, plen + 1);

    const int max_attempts = retry_transient ? 10 : 1;
    for (int attempt = 0; attempt < max_attempts; attempt++) {
        int s = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (s < 0) return -1;
        struct timeval tv = { .tv_sec = 2, .tv_usec = 0 };
        (void)setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        (void)setsockopt(s, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
        if (connect(s, (struct sockaddr *)&sa, sizeof(sa)) == 0) {
            return s;
        }
        int err = errno;
        close(s);
        if (!retry_transient || (err != ENOENT && err != ECONNREFUSED && err != EAGAIN)
            || attempt + 1 == max_attempts) {
            return -1;
        }
        struct timespec ts = { .tv_sec = 0, .tv_nsec = 50L * 1000L * 1000L };
        nanosleep(&ts, NULL);
    }
    return -1;
}

static bool send_slot_register(const char *sock_path, uint32_t slot_id, uint32_t pitch,
                               uint64_t mem_size, uint64_t offset, int fd) {
    int s = connect_slot_socket(sock_path, true);
    if (s < 0) return false;
    uint8_t msg[CRANVR_SLOT_MSG_LEN];
    encode_slot_msg(msg, CRANVR_SLOT_OP_REGISTER, slot_id, pitch, mem_size, offset);

    struct iovec iov = { .iov_base = msg, .iov_len = sizeof(msg) };
    union {
        char buf[CMSG_SPACE(sizeof(int))];
        struct cmsghdr align;
    } cbuf;
    memset(&cbuf, 0, sizeof(cbuf));
    struct msghdr mh;
    memset(&mh, 0, sizeof(mh));
    mh.msg_iov = &iov;
    mh.msg_iovlen = 1;
    mh.msg_control = cbuf.buf;
    mh.msg_controllen = sizeof(cbuf.buf);
    struct cmsghdr *cm = CMSG_FIRSTHDR(&mh);
    cm->cmsg_level = SOL_SOCKET;
    cm->cmsg_type = SCM_RIGHTS;
    cm->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cm), &fd, sizeof(int));

    ssize_t wr;
    do {
        wr = sendmsg(s, &mh, MSG_NOSIGNAL);
    } while (wr < 0 && errno == EINTR);
    size_t sent = (wr > 0) ? (size_t)wr : 0;
    while (sent > 0 && sent < sizeof(msg)) {
        ssize_t n = send(s, msg + sent, sizeof(msg) - sent, MSG_NOSIGNAL);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        sent += (size_t)n;
    }
    bool ok = false;
    if (sent == sizeof(msg)) {
        uint8_t ack = 0xFFu;
        ssize_t rd;
        do {
            rd = recv(s, &ack, 1, 0);
        } while (rd < 0 && errno == EINTR);
        ok = (rd == 1 && ack == CRANVR_SLOT_STATUS_OK);
    }
    close(s);
    return ok;
}

static bool send_slot_unregister(const char *sock_path, uint32_t slot_id) {
    if (!sock_path) return false;
    int s = connect_slot_socket(sock_path, false);
    if (s < 0) return false;
    uint8_t msg[CRANVR_SLOT_MSG_LEN];
    encode_slot_msg(msg, CRANVR_SLOT_OP_UNREG, slot_id, 0, 0, 0);
    size_t off = 0;
    while (off < sizeof(msg)) {
        ssize_t wr = send(s, msg + off, sizeof(msg) - off, MSG_NOSIGNAL);
        if (wr < 0 && errno == EINTR) continue;
        if (wr <= 0) break;
        off += (size_t)wr;
    }
    bool ok = false;
    if (off == sizeof(msg)) {
        uint8_t ack = 0xFFu;
        ssize_t rd;
        do {
            rd = recv(s, &ack, 1, 0);
        } while (rd < 0 && errno == EINTR);
        ok = (rd == 1 && ack == CRANVR_SLOT_STATUS_OK);
    }
    close(s);
    if (!ok) {
        fprintf(stderr, "cranvr-vk-layer: unregister slot %u failed on %s\n", slot_id, sock_path);
    }
    return ok;
}

static bool parse_slot_tag(const char *name, uint32_t *out_slot) {
    if (!name) return false;
    const size_t plen = sizeof(CRANVR_TAG_PREFIX) - 1;
    if (strncmp(name, CRANVR_TAG_PREFIX, plen) != 0) return false;
    const char *p = name + plen;
    if (p[0] < '0' || p[0] > '7') return false;
    if (p[1] != '\0') {
        /* DXVK appends a resource cookie suffix: "cranvr_stereo_slot_0 (11)". */
        if (p[1] != ' ' || p[2] != '(') return false;
        const char *q = p + 3;
        if (*q < '0' || *q > '9') return false;
        while (*q >= '0' && *q <= '9') q++;
        if (q[0] != ')' || q[1] != '\0') return false;
    }
    *out_slot = (uint32_t)(p[0] - '0');
    return true;
}

static VkExternalMemoryHandleTypeFlags find_image_export_types(const VkImageCreateInfo *info) {
    const VkBaseInStructure *cur = (const VkBaseInStructure *)info->pNext;
    while (cur) {
        if (cur->sType == VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO) {
            const VkExternalMemoryImageCreateInfo *em = (const VkExternalMemoryImageCreateInfo *)cur;
            return em->handleTypes;
        }
        cur = cur->pNext;
    }
    return 0;
}

static VkExternalMemoryHandleTypeFlags find_mem_export_types(const VkMemoryAllocateInfo *info) {
    const VkBaseInStructure *cur = (const VkBaseInStructure *)info->pNext;
    while (cur) {
        if (cur->sType == VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO) {
            const VkExportMemoryAllocateInfo *ex = (const VkExportMemoryAllocateInfo *)cur;
            return ex->handleTypes;
        }
        cur = cur->pNext;
    }
    return 0;
}

static bool has_device_group_cmd_masks(const void *pnext) {
    const VkBaseInStructure *cur = (const VkBaseInStructure *)pnext;
    while (cur) {
        if (cur->sType == VK_STRUCTURE_TYPE_DEVICE_GROUP_SUBMIT_INFO) {
            const VkDeviceGroupSubmitInfo *dg = (const VkDeviceGroupSubmitInfo *)cur;
            if (dg->commandBufferCount > 0) return true;
        }
        cur = cur->pNext;
    }
    return false;
}

static struct tracked_img *find_img_locked(struct dev_dispatch *d, VkImage img) {
    uint32_t b = hash_u64((uint64_t)(uintptr_t)img) & (CRANVR_IMG_BUCKETS - 1u);
    for (struct tracked_img *im = d->img_buckets[b]; im; im = im->next) {
        if (im->img == img) return im;
    }
    return NULL;
}

static VkImage find_view_img_locked(struct dev_dispatch *d, VkImageView view) {
    if (view == VK_NULL_HANDLE) return VK_NULL_HANDLE;
    uint32_t b = hash_u64((uint64_t)(uintptr_t)view) & (CRANVR_VIEW_BUCKETS - 1u);
    for (struct tracked_view *v = d->view_buckets[b]; v; v = v->next) {
        if (v->view == view) return v->img;
    }
    return VK_NULL_HANDLE;
}

static struct tracked_cmd *find_or_add_cmd_locked(struct dev_dispatch *d, VkCommandBuffer cmd,
                                                  VkCommandPool pool, bool create) {
    uint32_t b = hash_u64((uint64_t)(uintptr_t)cmd) & (CRANVR_CMD_BUCKETS - 1u);
    for (struct tracked_cmd *c = d->cmd_buckets[b]; c; c = c->next) {
        if (c->cmd == cmd) return c;
    }
    if (!create) return NULL;
    struct tracked_cmd *c = calloc(1, sizeof(*c));
    if (!c) return NULL;
    c->cmd = cmd;
    c->pool = pool;
    c->next = d->cmd_buckets[b];
    d->cmd_buckets[b] = c;
    return c;
}

static void clear_cmd_state_locked(struct dev_dispatch *d, VkCommandBuffer cmd, bool remove_entry) {
    uint32_t b = hash_u64((uint64_t)(uintptr_t)cmd) & (CRANVR_CMD_BUCKETS - 1u);
    struct tracked_cmd **p = &d->cmd_buckets[b];
    while (*p && (*p)->cmd != cmd) p = &(*p)->next;
    if (!*p) return;
    if (remove_entry) {
        struct tracked_cmd *dead = *p;
        *p = dead->next;
        free(dead);
    } else {
        (*p)->dirty_slot_mask = 0;
        memset((*p)->slot_img, 0, sizeof((*p)->slot_img));
        memset((*p)->slot_layout_valid, 0, sizeof((*p)->slot_layout_valid));
    }
}

static void clear_pool_cmds_locked(struct dev_dispatch *d, VkCommandPool pool, bool remove_entry) {
    for (uint32_t b = 0; b < CRANVR_CMD_BUCKETS; b++) {
        struct tracked_cmd **p = &d->cmd_buckets[b];
        while (*p) {
            if ((*p)->pool == pool) {
                if (remove_entry) {
                    struct tracked_cmd *dead = *p;
                    *p = dead->next;
                    free(dead);
                    continue;
                }
                (*p)->dirty_slot_mask = 0;
                memset((*p)->slot_img, 0, sizeof((*p)->slot_img));
                memset((*p)->slot_layout_valid, 0, sizeof((*p)->slot_layout_valid));
            }
            p = &(*p)->next;
        }
    }
}

static void record_queue_family(struct dev_dispatch *d, VkQueue q, uint32_t family) {
    if (!d || q == VK_NULL_HANDLE) return;
    pthread_mutex_lock(&d->mu);
    for (struct queue_rec *qr = d->queues; qr; qr = qr->next) {
        if (qr->queue == q) {
            qr->family = family;
            pthread_mutex_unlock(&d->mu);
            return;
        }
    }
    struct queue_rec *qr = calloc(1, sizeof(*qr));
    if (qr) {
        qr->queue = q;
        qr->family = family;
        qr->next = d->queues;
        d->queues = qr;
    }
    pthread_mutex_unlock(&d->mu);
}

static bool lookup_queue_family_locked(struct dev_dispatch *d, VkQueue q, uint32_t *out_family) {
    for (struct queue_rec *qr = d->queues; qr; qr = qr->next) {
        if (qr->queue == q) {
            *out_family = qr->family;
            return true;
        }
    }
    return false;
}

static void destroy_shadow_resources_under_submit_mu(struct dev_dispatch *d, VkDevice dev,
                                                     VkImage shadow_img, VkDeviceMemory shadow_mem) {
    if (shadow_img != VK_NULL_HANDLE || shadow_mem != VK_NULL_HANDLE) {
        if (d->dev_wait_idle) d->dev_wait_idle(dev);
        if (shadow_img != VK_NULL_HANDLE && d->destroy_image) {
            d->destroy_image(dev, shadow_img, NULL);
        }
        if (shadow_mem != VK_NULL_HANDLE && d->free_mem) {
            d->free_mem(dev, shadow_mem, NULL);
        }
    }
}

static void layer_get_device_queue(VkDevice dev, uint32_t family, uint32_t index, VkQueue *out_q) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return;
    d->get_dev_queue(dev, family, index, out_q);
    if (out_q && *out_q != VK_NULL_HANDLE) {
        record_queue_family(d, *out_q, family);
    }
}

static void layer_get_device_queue2(VkDevice dev, const VkDeviceQueueInfo2 *info, VkQueue *out_q) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return;
    d->get_dev_queue2(dev, info, out_q);
    if (info && out_q && *out_q != VK_NULL_HANDLE) {
        record_queue_family(d, *out_q, info->queueFamilyIndex);
    }
}

static VkResult layer_create_image(VkDevice dev, const VkImageCreateInfo *info,
                                   const VkAllocationCallbacks *alloc, VkImage *out_img) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->create_image(dev, info, alloc, out_img);
    if (res != VK_SUCCESS || !slot_socket_path()) return res;
    if (info->imageType != VK_IMAGE_TYPE_2D) return res;

    VkExternalMemoryHandleTypeFlags ext = find_image_export_types(info);
    if (ext == 0 && linear_copy_format(info->format) == VK_FORMAT_UNDEFINED) return res;

    struct tracked_img *rec = calloc(1, sizeof(*rec));
    if (rec) {
        rec->img = *out_img;
        rec->format = info->format;
        rec->width = info->extent.width;
        rec->height = info->extent.height;
        rec->tiling = info->tiling;
        rec->usage = info->usage;
        rec->export_types = ext;
        rec->pending_slot = -1;
        rec->registered_slot = -1;
        rec->current_layout = info->initialLayout;
        rec->shadow_layout = VK_IMAGE_LAYOUT_UNDEFINED;
        uint32_t b = hash_u64((uint64_t)(uintptr_t)(*out_img)) & (CRANVR_IMG_BUCKETS - 1u);
        pthread_mutex_lock(&d->mu);
        rec->next = d->img_buckets[b];
        d->img_buckets[b] = rec;
        pthread_mutex_unlock(&d->mu);
    }
    return res;
}

static void sync_shadow_active_count_locked(struct dev_dispatch *d) {
    uint32_t active = 0;
    for (uint32_t i = 0; i < CRANVR_MAX_SLOTS; i++) {
        if (d->shadow_slots[i] != NULL) active++;
    }
    atomic_store_explicit(&d->shadow_active_count, active, memory_order_release);
}

static void layer_destroy_image(VkDevice dev, VkImage img, const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return;
    if (img != VK_NULL_HANDLE) {
        /* Lock hierarchy: slot_io_mu -> shadow_submit_mu -> mu */
        pthread_mutex_lock(&d->slot_io_mu);
        pthread_mutex_lock(&d->shadow_submit_mu);
        int32_t unreg_slot = -1;
        VkImage old_shadow_img = VK_NULL_HANDLE;
        VkDeviceMemory old_shadow_mem = VK_NULL_HANDLE;
        uint32_t b = hash_u64((uint64_t)(uintptr_t)img) & (CRANVR_IMG_BUCKETS - 1u);
        pthread_mutex_lock(&d->mu);
        struct tracked_img **p = &d->img_buckets[b];
        while (*p && (*p)->img != img) p = &(*p)->next;
        if (*p) {
            struct tracked_img *dead = *p;
            *p = dead->next;
            unreg_slot = dead->registered_slot;
            if (dead->uses_shadow) {
                old_shadow_img = dead->shadow_img;
                old_shadow_mem = dead->shadow_mem;
                for (uint32_t i = 0; i < CRANVR_MAX_SLOTS; i++) {
                    if (d->shadow_slots[i] == dead) {
                        d->shadow_slots[i] = NULL;
                    }
                }
                sync_shadow_active_count_locked(d);
            }
            if (unreg_slot >= 0) {
                for (struct tracked_mem *m = d->mems; m; m = m->next) {
                    if (m->mem == dead->bound_mem && m->registered_slot == unreg_slot) {
                        m->registered_slot = -1;
                    }
                }
            }
            free(dead);
        }
        pthread_mutex_unlock(&d->mu);
        destroy_shadow_resources_under_submit_mu(d, dev, old_shadow_img, old_shadow_mem);
        pthread_mutex_unlock(&d->shadow_submit_mu);
        if (unreg_slot >= 0) {
            (void)send_slot_unregister(slot_socket_path(), (uint32_t)unreg_slot);
        }
        pthread_mutex_unlock(&d->slot_io_mu);
    }
    d->destroy_image(dev, img, alloc);
}

static VkResult layer_create_image_view(VkDevice dev, const VkImageViewCreateInfo *info,
                                        const VkAllocationCallbacks *alloc, VkImageView *out_view) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->create_img_view(dev, info, alloc, out_view);
    if (res != VK_SUCCESS || !slot_socket_path() || !info || !out_view || *out_view == VK_NULL_HANDLE) {
        return res;
    }
    pthread_mutex_lock(&d->mu);
    bool tracked = (find_img_locked(d, info->image) != NULL);
    if (tracked) {
        struct tracked_view *v = calloc(1, sizeof(*v));
        if (v) {
            v->view = *out_view;
            v->img = info->image;
            uint32_t b = hash_u64((uint64_t)(uintptr_t)(*out_view)) & (CRANVR_VIEW_BUCKETS - 1u);
            v->next = d->view_buckets[b];
            d->view_buckets[b] = v;
        }
    }
    pthread_mutex_unlock(&d->mu);
    return res;
}

static void layer_destroy_image_view(VkDevice dev, VkImageView view,
                                     const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return;
    if (view != VK_NULL_HANDLE) {
        uint32_t b = hash_u64((uint64_t)(uintptr_t)view) & (CRANVR_VIEW_BUCKETS - 1u);
        pthread_mutex_lock(&d->mu);
        struct tracked_view **p = &d->view_buckets[b];
        while (*p && (*p)->view != view) p = &(*p)->next;
        if (*p) {
            struct tracked_view *dead = *p;
            *p = dead->next;
            free(dead);
        }
        pthread_mutex_unlock(&d->mu);
    }
    d->destroy_img_view(dev, view, alloc);
}

static VkResult layer_create_framebuffer(VkDevice dev, const VkFramebufferCreateInfo *info,
                                         const VkAllocationCallbacks *alloc, VkFramebuffer *out_fb) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->create_fb(dev, info, alloc, out_fb);
    if (res != VK_SUCCESS || !slot_socket_path() || !info || !out_fb
        || *out_fb == VK_NULL_HANDLE || info->attachmentCount == 0 || !info->pAttachments) {
        return res;
    }
    pthread_mutex_lock(&d->mu);
    bool any_tracked = false;
    for (uint32_t i = 0; i < info->attachmentCount; i++) {
        if (find_view_img_locked(d, info->pAttachments[i]) != VK_NULL_HANDLE) {
            any_tracked = true;
            break;
        }
    }
    if (any_tracked) {
        struct tracked_fb *fb = calloc(1, sizeof(*fb));
        VkImage *imgs = calloc(info->attachmentCount, sizeof(*imgs));
        if (fb && imgs) {
            fb->fb = *out_fb;
            fb->count = info->attachmentCount;
            fb->imgs = imgs;
            for (uint32_t i = 0; i < info->attachmentCount; i++) {
                imgs[i] = find_view_img_locked(d, info->pAttachments[i]);
            }
            fb->next = d->fbs;
            d->fbs = fb;
        } else {
            free(fb);
            free(imgs);
        }
    }
    pthread_mutex_unlock(&d->mu);
    return res;
}

static void layer_destroy_framebuffer(VkDevice dev, VkFramebuffer fb,
                                      const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return;
    if (fb != VK_NULL_HANDLE) {
        pthread_mutex_lock(&d->mu);
        struct tracked_fb **p = &d->fbs;
        while (*p && (*p)->fb != fb) p = &(*p)->next;
        if (*p) {
            struct tracked_fb *dead = *p;
            *p = dead->next;
            free(dead->imgs);
            free(dead);
        }
        pthread_mutex_unlock(&d->mu);
    }
    d->destroy_fb(dev, fb, alloc);
}

static void record_render_pass_layouts(struct dev_dispatch *d, VkRenderPass rp,
                                       uint32_t count, const VkImageLayout *finals) {
    if (!d || rp == VK_NULL_HANDLE || count == 0 || !finals) return;
    struct tracked_rp *rec = calloc(1, sizeof(*rec));
    VkImageLayout *arr = calloc(count, sizeof(*arr));
    if (!rec || !arr) {
        free(rec);
        free(arr);
        return;
    }
    rec->rp = rp;
    rec->count = count;
    rec->final_layouts = arr;
    memcpy(arr, finals, count * sizeof(*arr));
    pthread_mutex_lock(&d->mu);
    rec->next = d->rps;
    d->rps = rec;
    pthread_mutex_unlock(&d->mu);
}

static VkResult layer_create_render_pass(VkDevice dev, const VkRenderPassCreateInfo *info,
                                         const VkAllocationCallbacks *alloc, VkRenderPass *out_rp) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->create_rp(dev, info, alloc, out_rp);
    if (res == VK_SUCCESS && slot_socket_path() && info && out_rp
        && info->attachmentCount > 0 && info->pAttachments) {
        VkImageLayout *finals = calloc(info->attachmentCount, sizeof(*finals));
        if (finals) {
            for (uint32_t i = 0; i < info->attachmentCount; i++) {
                finals[i] = info->pAttachments[i].finalLayout;
            }
            record_render_pass_layouts(d, *out_rp, info->attachmentCount, finals);
            free(finals);
        }
    }
    return res;
}

static VkResult layer_create_render_pass2_impl(VkDevice dev, const VkRenderPassCreateInfo2 *info,
                                               const VkAllocationCallbacks *alloc,
                                               VkRenderPass *out_rp, bool khr) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = khr ? d->create_rp2_khr(dev, info, alloc, out_rp)
                       : d->create_rp2(dev, info, alloc, out_rp);
    if (res == VK_SUCCESS && slot_socket_path() && info && out_rp
        && info->attachmentCount > 0 && info->pAttachments) {
        VkImageLayout *finals = calloc(info->attachmentCount, sizeof(*finals));
        if (finals) {
            for (uint32_t i = 0; i < info->attachmentCount; i++) {
                finals[i] = info->pAttachments[i].finalLayout;
            }
            record_render_pass_layouts(d, *out_rp, info->attachmentCount, finals);
            free(finals);
        }
    }
    return res;
}

static VkResult layer_create_render_pass2(VkDevice dev, const VkRenderPassCreateInfo2 *info,
                                          const VkAllocationCallbacks *alloc, VkRenderPass *out_rp) {
    return layer_create_render_pass2_impl(dev, info, alloc, out_rp, false);
}

static VkResult layer_create_render_pass2_khr(VkDevice dev, const VkRenderPassCreateInfo2 *info,
                                              const VkAllocationCallbacks *alloc,
                                              VkRenderPass *out_rp) {
    return layer_create_render_pass2_impl(dev, info, alloc, out_rp, true);
}

static void layer_destroy_render_pass(VkDevice dev, VkRenderPass rp,
                                      const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return;
    if (rp != VK_NULL_HANDLE) {
        pthread_mutex_lock(&d->mu);
        struct tracked_rp **p = &d->rps;
        while (*p && (*p)->rp != rp) p = &(*p)->next;
        if (*p) {
            struct tracked_rp *dead = *p;
            *p = dead->next;
            free(dead->final_layouts);
            free(dead);
        }
        pthread_mutex_unlock(&d->mu);
    }
    d->destroy_rp(dev, rp, alloc);
}

static VkResult layer_alloc_memory(VkDevice dev, const VkMemoryAllocateInfo *info,
                                   const VkAllocationCallbacks *alloc, VkDeviceMemory *out_mem) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->alloc_mem(dev, info, alloc, out_mem);
    if (res != VK_SUCCESS || !slot_socket_path()) return res;
    VkExternalMemoryHandleTypeFlags ext = find_mem_export_types(info);
    if (ext == 0) return res;

    struct tracked_mem *rec = calloc(1, sizeof(*rec));
    if (rec) {
        rec->mem = *out_mem;
        rec->size = (uint64_t)info->allocationSize;
        rec->export_types = ext;
        rec->registered_slot = -1;
        pthread_mutex_lock(&d->mu);
        rec->next = d->mems;
        d->mems = rec;
        pthread_mutex_unlock(&d->mu);
    }
    return res;
}

static void layer_free_memory(VkDevice dev, VkDeviceMemory mem, const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return;
    if (mem != VK_NULL_HANDLE) {
        pthread_mutex_lock(&d->slot_io_mu);
        int32_t unreg_slot = -1;
        pthread_mutex_lock(&d->mu);
        struct tracked_mem **p = &d->mems;
        while (*p && (*p)->mem != mem) p = &(*p)->next;
        if (*p) {
            struct tracked_mem *dead = *p;
            *p = dead->next;
            unreg_slot = dead->registered_slot;
            for (uint32_t b = 0; b < CRANVR_IMG_BUCKETS; b++) {
                for (struct tracked_img *im = d->img_buckets[b]; im; im = im->next) {
                    if (im->bound && im->bound_mem == mem) {
                        im->bound = false;
                        im->bound_mem = VK_NULL_HANDLE;
                        if (im->registered_slot == unreg_slot && !im->uses_shadow) {
                            im->registered_slot = -1;
                        }
                    }
                }
            }
            free(dead);
        }
        pthread_mutex_unlock(&d->mu);
        if (unreg_slot >= 0) {
            (void)send_slot_unregister(slot_socket_path(), (uint32_t)unreg_slot);
        }
        pthread_mutex_unlock(&d->slot_io_mu);
    }
    d->free_mem(dev, mem, alloc);
}

static void export_tagged_image(struct dev_dispatch *d, VkDevice dev, VkImage img, uint32_t slot_id);

static void record_bind(struct dev_dispatch *d, VkDevice dev, VkImage img,
                        VkDeviceMemory mem, uint64_t offset) {
    int32_t pending = -1;
    pthread_mutex_lock(&d->mu);
    struct tracked_img *im = find_img_locked(d, img);
    if (im) {
        im->bound = true;
        im->bound_mem = mem;
        im->bind_offset = offset;
        pending = im->pending_slot;
        im->pending_slot = -1;
    }
    pthread_mutex_unlock(&d->mu);
    if (pending >= 0) {
        export_tagged_image(d, dev, img, (uint32_t)pending);
    }
}

static VkResult layer_bind_image_memory(VkDevice dev, VkImage img, VkDeviceMemory mem,
                                        VkDeviceSize offset) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->bind_img_mem(dev, img, mem, offset);
    if (res == VK_SUCCESS && slot_socket_path()) {
        record_bind(d, dev, img, mem, (uint64_t)offset);
    }
    return res;
}

static VkResult layer_bind_image_memory2_impl(VkDevice dev, uint32_t count,
                                              const VkBindImageMemoryInfo *infos, bool khr) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = khr ? d->bind_img_mem2_khr(dev, count, infos) : d->bind_img_mem2(dev, count, infos);
    if (res == VK_SUCCESS && slot_socket_path()) {
        for (uint32_t i = 0; i < count; i++) {
            record_bind(d, dev, infos[i].image, infos[i].memory, (uint64_t)infos[i].memoryOffset);
        }
    }
    return res;
}

static VkResult layer_bind_image_memory2(VkDevice dev, uint32_t count,
                                         const VkBindImageMemoryInfo *infos) {
    return layer_bind_image_memory2_impl(dev, count, infos, false);
}

static VkResult layer_bind_image_memory2_khr(VkDevice dev, uint32_t count,
                                             const VkBindImageMemoryInfo *infos) {
    return layer_bind_image_memory2_impl(dev, count, infos, true);
}

static bool create_shadow_export(struct dev_dispatch *d, VkDevice dev, VkFormat copy_fmt,
                                 uint32_t width, uint32_t height,
                                 VkImage *out_img, VkDeviceMemory *out_mem,
                                 uint32_t *out_pitch, uint64_t *out_size,
                                 uint64_t *out_offset, int *out_fd) {
    if (!d->create_image || !d->get_img_reqs || !d->alloc_mem || !d->bind_img_mem
        || !d->get_img_layout || !d->get_mem_fd || !d->destroy_image || !d->free_mem) {
        return false;
    }
    VkExternalMemoryImageCreateInfo emi = {
        .sType = VK_STRUCTURE_TYPE_EXTERNAL_MEMORY_IMAGE_CREATE_INFO,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    VkImageCreateInfo ici = {
        .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
        .pNext = &emi,
        .imageType = VK_IMAGE_TYPE_2D,
        .format = copy_fmt,
        .extent = { width, height, 1 },
        .mipLevels = 1,
        .arrayLayers = 1,
        .samples = VK_SAMPLE_COUNT_1_BIT,
        .tiling = VK_IMAGE_TILING_LINEAR,
        .usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT,
        .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
        .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
    };
    VkImage simg = VK_NULL_HANDLE;
    if (d->create_image(dev, &ici, NULL, &simg) != VK_SUCCESS) {
        return false;
    }
    VkMemoryRequirements mr;
    d->get_img_reqs(dev, simg, &mr);
    int mt = find_mem_type(&d->mem_props, mr.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (mt < 0) mt = find_mem_type(&d->mem_props, mr.memoryTypeBits, 0);
    if (mt < 0) {
        d->destroy_image(dev, simg, NULL);
        return false;
    }
    VkMemoryDedicatedAllocateInfo dai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_ALLOCATE_INFO,
        .image = simg,
    };
    VkExportMemoryAllocateInfo eai = {
        .sType = VK_STRUCTURE_TYPE_EXPORT_MEMORY_ALLOCATE_INFO,
        .pNext = &dai,
        .handleTypes = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    VkMemoryAllocateInfo mai = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
        .pNext = &eai,
        .allocationSize = mr.size,
        .memoryTypeIndex = (uint32_t)mt,
    };
    VkDeviceMemory smem = VK_NULL_HANDLE;
    if (d->alloc_mem(dev, &mai, NULL, &smem) != VK_SUCCESS) {
        d->destroy_image(dev, simg, NULL);
        return false;
    }
    if (d->bind_img_mem(dev, simg, smem, 0) != VK_SUCCESS) {
        d->free_mem(dev, smem, NULL);
        d->destroy_image(dev, simg, NULL);
        return false;
    }
    VkImageSubresource sub = { .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT, .mipLevel = 0, .arrayLayer = 0 };
    VkSubresourceLayout lay;
    memset(&lay, 0, sizeof(lay));
    d->get_img_layout(dev, simg, &sub, &lay);
    if (lay.rowPitch == 0 || lay.rowPitch > UINT32_MAX) {
        d->free_mem(dev, smem, NULL);
        d->destroy_image(dev, simg, NULL);
        return false;
    }
    VkMemoryGetFdInfoKHR gfi = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
        .memory = smem,
        .handleType = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT,
    };
    int fd = -1;
    if (d->get_mem_fd(dev, &gfi, &fd) != VK_SUCCESS || fd < 0) {
        d->free_mem(dev, smem, NULL);
        d->destroy_image(dev, simg, NULL);
        return false;
    }
    *out_img = simg;
    *out_mem = smem;
    *out_pitch = (uint32_t)lay.rowPitch;
    *out_size = (uint64_t)mr.size;
    *out_offset = (uint64_t)lay.offset;
    *out_fd = fd;
    return true;
}

static void export_tagged_image(struct dev_dispatch *d, VkDevice dev, VkImage img, uint32_t slot_id) {
    const char *sock_path = slot_socket_path();
    if (!sock_path || !d->get_mem_fd) return;

    VkDeviceMemory mem = VK_NULL_HANDLE;
    uint64_t mem_size = 0;
    uint64_t offset = 0;
    VkImageTiling tiling = VK_IMAGE_TILING_OPTIMAL;
    VkFormat fmt = VK_FORMAT_UNDEFINED;
    uint32_t width = 0, height = 0;
    VkImageUsageFlags usage = 0;
    VkExternalMemoryHandleTypeFlags common_types = 0;
    bool deferred_unbound = false;
    bool found_any = false;

    pthread_mutex_lock(&d->mu);
    struct tracked_img *found_img = find_img_locked(d, img);
    struct tracked_mem *found_mem = NULL;
    if (found_img) {
        found_any = true;
        fmt = found_img->format;
        width = found_img->width;
        height = found_img->height;
        tiling = found_img->tiling;
        usage = found_img->usage;
        if (!found_img->bound) {
            found_img->pending_slot = (int32_t)slot_id;
            deferred_unbound = true;
        } else {
            for (struct tracked_mem *m = d->mems; m; m = m->next) {
                if (m->mem == found_img->bound_mem) {
                    found_mem = m;
                    break;
                }
            }
            if (found_mem) {
                common_types = found_img->export_types & found_mem->export_types;
                mem = found_mem->mem;
                mem_size = found_mem->size;
                offset = found_img->bind_offset;
            }
        }
    }
    pthread_mutex_unlock(&d->mu);
    if (deferred_unbound) return;

    VkFormat copy_fmt = linear_copy_format(fmt);
    if (!found_any || copy_fmt == VK_FORMAT_UNDEFINED || width == 0 || height == 0) {
        fprintf(stderr, "cranvr-vk-layer: slot %u rejected (unsupported format=%d or untracked image)\n",
                slot_id, (int)fmt);
        return;
    }

    VkExternalMemoryHandleTypeFlagBits chosen = 0;
    if (common_types & VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT) {
        chosen = VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
    } else if (common_types & VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT) {
        chosen = VK_EXTERNAL_MEMORY_HANDLE_TYPE_DMA_BUF_BIT_EXT;
    }

    int fd = -1;
    uint32_t pitch = 0;
    bool use_shadow = false;
    VkImage shadow_img = VK_NULL_HANDLE;
    VkDeviceMemory shadow_mem = VK_NULL_HANDLE;

    if (chosen && mem != VK_NULL_HANDLE && mem_size > 0
        && (tiling == VK_IMAGE_TILING_LINEAR || offset == 0)) {
        bool layout_ok = true;
        uint64_t direct_offset = offset;
        uint32_t direct_pitch = 0;
        if (tiling == VK_IMAGE_TILING_LINEAR) {
            if (!d->get_img_layout) {
                layout_ok = false;
            } else {
                VkImageSubresource sub = { .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT, .mipLevel = 0, .arrayLayer = 0 };
                VkSubresourceLayout lay;
                memset(&lay, 0, sizeof(lay));
                d->get_img_layout(dev, img, &sub, &lay);
                if (lay.rowPitch == 0 || lay.rowPitch > UINT32_MAX) {
                    layout_ok = false;
                } else {
                    direct_pitch = (uint32_t)lay.rowPitch;
                    direct_offset += (uint64_t)lay.offset;
                }
            }
        }
        if (layout_ok) {
            VkMemoryGetFdInfoKHR gfi = {
                .sType = VK_STRUCTURE_TYPE_MEMORY_GET_FD_INFO_KHR,
                .memory = mem,
                .handleType = chosen,
            };
            VkResult r = d->get_mem_fd(dev, &gfi, &fd);
            if (r == VK_SUCCESS && fd >= 0) {
                pitch = direct_pitch;
                offset = direct_offset;
            } else {
                fd = -1;
            }
        }
    }

    if (fd < 0) {
        /* Fallback for ICDs (such as Mesa Venus) where optimal images are not directly
         * exportable: require TRANSFER_SRC on source image and create a linear OPAQUE_FD shadow. */
        if ((usage & VK_IMAGE_USAGE_TRANSFER_SRC_BIT) == 0) {
            fprintf(stderr, "cranvr-vk-layer: slot %u image lacks exportable FD backing and TRANSFER_SRC usage (usage=0x%x)\n",
                    slot_id, usage);
            return;
        }
        if (!create_shadow_export(d, dev, copy_fmt, width, height,
                                  &shadow_img, &shadow_mem, &pitch, &mem_size, &offset, &fd)) {
            fprintf(stderr, "cranvr-vk-layer: slot %u shadow linear export allocation failed\n", slot_id);
            return;
        }
        use_shadow = true;
    }

    /* Lock hierarchy: slot_io_mu -> shadow_submit_mu -> mu */
    pthread_mutex_lock(&d->slot_io_mu);
    bool sent = send_slot_register(sock_path, slot_id, pitch, mem_size, offset, fd);
    close(fd);
    if (!sent) {
        pthread_mutex_unlock(&d->slot_io_mu);
        pthread_mutex_lock(&d->shadow_submit_mu);
        destroy_shadow_resources_under_submit_mu(d, dev, shadow_img, shadow_mem);
        pthread_mutex_unlock(&d->shadow_submit_mu);
        fprintf(stderr, "cranvr-vk-layer: failed to register slot %u on %s\n", slot_id, sock_path);
        return;
    }

    VkImage old_shadow_img = VK_NULL_HANDLE;
    VkDeviceMemory old_shadow_mem = VK_NULL_HANDLE;
    pthread_mutex_lock(&d->shadow_submit_mu);
    pthread_mutex_lock(&d->mu);
    for (uint32_t b = 0; b < CRANVR_IMG_BUCKETS; b++) {
        for (struct tracked_img *im = d->img_buckets[b]; im; im = im->next) {
            if (im->img == img) {
                im->registered_slot = (int32_t)slot_id;
                if (im->uses_shadow) {
                    old_shadow_img = im->shadow_img;
                    old_shadow_mem = im->shadow_mem;
                    for (uint32_t i = 0; i < CRANVR_MAX_SLOTS; i++) {
                        if (d->shadow_slots[i] == im) {
                            d->shadow_slots[i] = NULL;
                        }
                    }
                }
                im->uses_shadow = use_shadow;
                im->shadow_img = shadow_img;
                im->shadow_mem = shadow_mem;
                im->shadow_layout = VK_IMAGE_LAYOUT_UNDEFINED;
                if (use_shadow) {
                    d->shadow_slots[slot_id] = im;
                }
            } else if (im->registered_slot == (int32_t)slot_id) {
                im->registered_slot = -1;
                if (im->uses_shadow && d->shadow_slots[slot_id] == im) {
                    d->shadow_slots[slot_id] = NULL;
                }
            }
        }
    }
    sync_shadow_active_count_locked(d);
    for (struct tracked_mem *m = d->mems; m; m = m->next) {
        if (!use_shadow && m->mem == mem) {
            m->registered_slot = (int32_t)slot_id;
        } else if (m->registered_slot == (int32_t)slot_id) {
            m->registered_slot = -1;
        }
    }
    pthread_mutex_unlock(&d->mu);
    destroy_shadow_resources_under_submit_mu(d, dev, old_shadow_img, old_shadow_mem);
    pthread_mutex_unlock(&d->shadow_submit_mu);
    pthread_mutex_unlock(&d->slot_io_mu);
}

static VkResult layer_set_debug_utils_object_name(VkDevice dev,
                                                  const VkDebugUtilsObjectNameInfoEXT *info) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return VK_SUCCESS;
    VkResult res = VK_SUCCESS;
    if (d->set_debug_name) {
        res = d->set_debug_name(dev, info);
    }
    uint32_t slot_id = 0;
    if (info && info->objectType == VK_OBJECT_TYPE_IMAGE
        && parse_slot_tag(info->pObjectName, &slot_id)) {
        export_tagged_image(d, dev, (VkImage)(uintptr_t)info->objectHandle, slot_id);
    }
    return res;
}

static void note_cmd_image_touch_locked(struct dev_dispatch *d, VkCommandBuffer cmd, VkImage img,
                                        bool has_layout, VkImageLayout new_layout) {
    if (img == VK_NULL_HANDLE) return;
    int32_t match_slot = -1;
    for (uint32_t s = 0; s < CRANVR_MAX_SLOTS; s++) {
        if (d->shadow_slots[s] && d->shadow_slots[s]->img == img) {
            match_slot = (int32_t)s;
            break;
        }
    }
    if (match_slot >= 0) {
        struct tracked_cmd *c = find_or_add_cmd_locked(d, cmd, VK_NULL_HANDLE, true);
        if (c) {
            if (c->slot_img[match_slot] != img) {
                c->slot_img[match_slot] = img;
                c->slot_layout_valid[match_slot] = false;
            }
            c->dirty_slot_mask |= (1u << (uint32_t)match_slot);
            if (has_layout && new_layout != VK_IMAGE_LAYOUT_UNDEFINED
                && new_layout != VK_IMAGE_LAYOUT_PREINITIALIZED) {
                c->slot_layout[match_slot] = new_layout;
                c->slot_layout_valid[match_slot] = true;
            }
        }
    }
}

static void note_cmd_image_touch(struct dev_dispatch *d, VkCommandBuffer cmd, VkImage img,
                                 bool has_layout, VkImageLayout new_layout) {
    if (!d || img == VK_NULL_HANDLE) return;
    if (atomic_load_explicit(&d->shadow_active_count, memory_order_acquire) == 0) return;
    pthread_mutex_lock(&d->mu);
    note_cmd_image_touch_locked(d, cmd, img, has_layout, new_layout);
    pthread_mutex_unlock(&d->mu);
}

static void note_cmd_render_pass_touch(struct dev_dispatch *d, VkCommandBuffer cmd,
                                       VkRenderPass rp_handle, VkFramebuffer fb_handle) {
    if (!d || fb_handle == VK_NULL_HANDLE) return;
    if (atomic_load_explicit(&d->shadow_active_count, memory_order_acquire) == 0) return;
    pthread_mutex_lock(&d->mu);
    struct tracked_fb *fb = NULL;
    for (struct tracked_fb *f = d->fbs; f; f = f->next) {
        if (f->fb == fb_handle) {
            fb = f;
            break;
        }
    }
    if (fb) {
        struct tracked_rp *rp = NULL;
        for (struct tracked_rp *r = d->rps; r; r = r->next) {
            if (r->rp == rp_handle) {
                rp = r;
                break;
            }
        }
        for (uint32_t i = 0; i < fb->count; i++) {
            if (fb->imgs[i] == VK_NULL_HANDLE) continue;
            bool has_final = (rp != NULL && i < rp->count);
            VkImageLayout lay = has_final ? rp->final_layouts[i] : VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL;
            note_cmd_image_touch_locked(d, cmd, fb->imgs[i], true, lay);
        }
    }
    pthread_mutex_unlock(&d->mu);
}

static VkResult layer_alloc_cmd_bufs(VkDevice dev, const VkCommandBufferAllocateInfo *info,
                                     VkCommandBuffer *out_cmds) {
    struct dev_dispatch *d = find_dev(dev, false);
    VkResult res = d->alloc_cmd_bufs(dev, info, out_cmds);
    if (res == VK_SUCCESS && slot_socket_path()) {
        pthread_mutex_lock(&d->mu);
        for (uint32_t i = 0; i < info->commandBufferCount; i++) {
            struct tracked_cmd *c = find_or_add_cmd_locked(d, out_cmds[i], info->commandPool, true);
            if (c) {
                c->pool = info->commandPool;
                c->dirty_slot_mask = 0;
                memset(c->slot_layout_valid, 0, sizeof(c->slot_layout_valid));
            }
        }
        pthread_mutex_unlock(&d->mu);
    }
    return res;
}

static void layer_free_cmd_bufs(VkDevice dev, VkCommandPool pool, uint32_t count,
                                const VkCommandBuffer *cmds) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (d && cmds) {
        pthread_mutex_lock(&d->mu);
        for (uint32_t i = 0; i < count; i++) {
            clear_cmd_state_locked(d, cmds[i], true);
        }
        pthread_mutex_unlock(&d->mu);
    }
    if (d) d->free_cmd_bufs(dev, pool, count, cmds);
}

static VkResult layer_reset_cmd_buf(VkCommandBuffer cmd, VkCommandBufferResetFlags flags) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (d) {
        pthread_mutex_lock(&d->mu);
        clear_cmd_state_locked(d, cmd, false);
        pthread_mutex_unlock(&d->mu);
        return d->reset_cmd_buf(cmd, flags);
    }
    return VK_SUCCESS;
}

static VkResult layer_begin_cmd_buf(VkCommandBuffer cmd, const VkCommandBufferBeginInfo *info) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (d) {
        pthread_mutex_lock(&d->mu);
        clear_cmd_state_locked(d, cmd, false);
        pthread_mutex_unlock(&d->mu);
        return d->begin_cmd_buf(cmd, info);
    }
    return VK_SUCCESS;
}

static VkResult layer_reset_cmd_pool(VkDevice dev, VkCommandPool pool, VkCommandPoolResetFlags flags) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (d) {
        pthread_mutex_lock(&d->mu);
        clear_pool_cmds_locked(d, pool, false);
        pthread_mutex_unlock(&d->mu);
        return d->reset_cmd_pool(dev, pool, flags);
    }
    return VK_SUCCESS;
}

static void layer_destroy_cmd_pool(VkDevice dev, VkCommandPool pool,
                                   const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, false);
    if (d) {
        pthread_mutex_lock(&d->mu);
        clear_pool_cmds_locked(d, pool, true);
        pthread_mutex_unlock(&d->mu);
        d->destroy_cmd_pool(dev, pool, alloc);
    }
}

static void layer_cmd_begin_rp(VkCommandBuffer cmd, const VkRenderPassBeginInfo *info,
                               VkSubpassContents contents) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    d->cmd_begin_rp(cmd, info, contents);
    if (info) note_cmd_render_pass_touch(d, cmd, info->renderPass, info->framebuffer);
}

static void layer_cmd_begin_rp2_impl(VkCommandBuffer cmd, const VkRenderPassBeginInfo *info,
                                     const VkSubpassBeginInfo *subpass, bool khr) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    if (khr) d->cmd_begin_rp2_khr(cmd, info, subpass);
    else d->cmd_begin_rp2(cmd, info, subpass);
    if (info) note_cmd_render_pass_touch(d, cmd, info->renderPass, info->framebuffer);
}

static void layer_cmd_begin_rp2(VkCommandBuffer cmd, const VkRenderPassBeginInfo *info,
                                const VkSubpassBeginInfo *subpass) {
    layer_cmd_begin_rp2_impl(cmd, info, subpass, false);
}

static void layer_cmd_begin_rp2_khr(VkCommandBuffer cmd, const VkRenderPassBeginInfo *info,
                                    const VkSubpassBeginInfo *subpass) {
    layer_cmd_begin_rp2_impl(cmd, info, subpass, true);
}

static void layer_cmd_begin_rendering_impl(VkCommandBuffer cmd, const VkRenderingInfo *info,
                                           bool khr) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    if (khr) d->cmd_begin_rendering_khr(cmd, info);
    else d->cmd_begin_rendering(cmd, info);
    if (!info || !info->pColorAttachments
        || atomic_load_explicit(&d->shadow_active_count, memory_order_acquire) == 0) {
        return;
    }
    pthread_mutex_lock(&d->mu);
    for (uint32_t i = 0; i < info->colorAttachmentCount; i++) {
        const VkRenderingAttachmentInfo *att = &info->pColorAttachments[i];
        VkImage img = find_view_img_locked(d, att->imageView);
        if (img != VK_NULL_HANDLE) {
            note_cmd_image_touch_locked(d, cmd, img, true, att->imageLayout);
        }
        if (att->resolveImageView != VK_NULL_HANDLE) {
            VkImage rimg = find_view_img_locked(d, att->resolveImageView);
            if (rimg != VK_NULL_HANDLE) {
                note_cmd_image_touch_locked(d, cmd, rimg, true, att->resolveImageLayout);
            }
        }
    }
    pthread_mutex_unlock(&d->mu);
}

static void layer_cmd_begin_rendering(VkCommandBuffer cmd, const VkRenderingInfo *info) {
    layer_cmd_begin_rendering_impl(cmd, info, false);
}

static void layer_cmd_begin_rendering_khr(VkCommandBuffer cmd, const VkRenderingInfo *info) {
    layer_cmd_begin_rendering_impl(cmd, info, true);
}

static void layer_cmd_pipeline_barrier(VkCommandBuffer cmd, VkPipelineStageFlags src,
                                       VkPipelineStageFlags dst, VkDependencyFlags dep,
                                       uint32_t mc, const VkMemoryBarrier *mb,
                                       uint32_t bc, const VkBufferMemoryBarrier *bb,
                                       uint32_t ic, const VkImageMemoryBarrier *ib) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (d) {
        d->cmd_pipeline_barrier(cmd, src, dst, dep, mc, mb, bc, bb, ic, ib);
        if (ib && atomic_load_explicit(&d->shadow_active_count, memory_order_acquire) > 0) {
            pthread_mutex_lock(&d->mu);
            for (uint32_t i = 0; i < ic; i++) {
                note_cmd_image_touch_locked(d, cmd, ib[i].image, true, ib[i].newLayout);
            }
            pthread_mutex_unlock(&d->mu);
        }
    }
}

static void layer_cmd_pipeline_barrier2_impl(VkCommandBuffer cmd, const VkDependencyInfo *dep, bool khr) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    if (khr) d->cmd_pipeline_barrier2_khr(cmd, dep);
    else d->cmd_pipeline_barrier2(cmd, dep);
    if (dep && dep->pImageMemoryBarriers
        && atomic_load_explicit(&d->shadow_active_count, memory_order_acquire) > 0) {
        pthread_mutex_lock(&d->mu);
        for (uint32_t i = 0; i < dep->imageMemoryBarrierCount; i++) {
            note_cmd_image_touch_locked(d, cmd, dep->pImageMemoryBarriers[i].image, true,
                                        dep->pImageMemoryBarriers[i].newLayout);
        }
        pthread_mutex_unlock(&d->mu);
    }
}

static void layer_cmd_pipeline_barrier2(VkCommandBuffer cmd, const VkDependencyInfo *dep) {
    layer_cmd_pipeline_barrier2_impl(cmd, dep, false);
}

static void layer_cmd_pipeline_barrier2_khr(VkCommandBuffer cmd, const VkDependencyInfo *dep) {
    layer_cmd_pipeline_barrier2_impl(cmd, dep, true);
}

static void layer_cmd_copy_image(VkCommandBuffer cmd, VkImage src, VkImageLayout src_lay,
                                 VkImage dst, VkImageLayout dst_lay,
                                 uint32_t count, const VkImageCopy *regions) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    d->cmd_copy_image(cmd, src, src_lay, dst, dst_lay, count, regions);
    note_cmd_image_touch(d, cmd, dst, true, dst_lay);
}

static void layer_cmd_copy_image2_impl(VkCommandBuffer cmd, const VkCopyImageInfo2 *info, bool khr) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    if (khr) d->cmd_copy_image2_khr(cmd, info);
    else d->cmd_copy_image2(cmd, info);
    if (info) note_cmd_image_touch(d, cmd, info->dstImage, true, info->dstImageLayout);
}

static void layer_cmd_copy_image2(VkCommandBuffer cmd, const VkCopyImageInfo2 *info) {
    layer_cmd_copy_image2_impl(cmd, info, false);
}

static void layer_cmd_copy_image2_khr(VkCommandBuffer cmd, const VkCopyImageInfo2 *info) {
    layer_cmd_copy_image2_impl(cmd, info, true);
}

static void layer_cmd_blit_image(VkCommandBuffer cmd, VkImage src, VkImageLayout src_lay,
                                 VkImage dst, VkImageLayout dst_lay, uint32_t count,
                                 const VkImageBlit *regions, VkFilter filter) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    d->cmd_blit_image(cmd, src, src_lay, dst, dst_lay, count, regions, filter);
    note_cmd_image_touch(d, cmd, dst, true, dst_lay);
}

static void layer_cmd_blit_image2_impl(VkCommandBuffer cmd, const VkBlitImageInfo2 *info, bool khr) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    if (khr) d->cmd_blit_image2_khr(cmd, info);
    else d->cmd_blit_image2(cmd, info);
    if (info) note_cmd_image_touch(d, cmd, info->dstImage, true, info->dstImageLayout);
}

static void layer_cmd_blit_image2(VkCommandBuffer cmd, const VkBlitImageInfo2 *info) {
    layer_cmd_blit_image2_impl(cmd, info, false);
}

static void layer_cmd_blit_image2_khr(VkCommandBuffer cmd, const VkBlitImageInfo2 *info) {
    layer_cmd_blit_image2_impl(cmd, info, true);
}

static void layer_cmd_copy_buf_to_img(VkCommandBuffer cmd, VkBuffer src, VkImage dst,
                                      VkImageLayout dst_lay, uint32_t count,
                                      const VkBufferImageCopy *regions) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    d->cmd_copy_buf_to_img(cmd, src, dst, dst_lay, count, regions);
    note_cmd_image_touch(d, cmd, dst, true, dst_lay);
}

static void layer_cmd_copy_buf_to_img2_impl(VkCommandBuffer cmd,
                                            const VkCopyBufferToImageInfo2 *info, bool khr) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    if (khr) d->cmd_copy_buf_to_img2_khr(cmd, info);
    else d->cmd_copy_buf_to_img2(cmd, info);
    if (info) note_cmd_image_touch(d, cmd, info->dstImage, true, info->dstImageLayout);
}

static void layer_cmd_copy_buf_to_img2(VkCommandBuffer cmd, const VkCopyBufferToImageInfo2 *info) {
    layer_cmd_copy_buf_to_img2_impl(cmd, info, false);
}

static void layer_cmd_copy_buf_to_img2_khr(VkCommandBuffer cmd, const VkCopyBufferToImageInfo2 *info) {
    layer_cmd_copy_buf_to_img2_impl(cmd, info, true);
}

static void layer_cmd_clear_color_img(VkCommandBuffer cmd, VkImage img, VkImageLayout lay,
                                      const VkClearColorValue *color, uint32_t count,
                                      const VkImageSubresourceRange *ranges) {
    struct dev_dispatch *d = find_dev(cmd, false);
    if (!d) return;
    d->cmd_clear_color_img(cmd, img, lay, color, count, ranges);
    note_cmd_image_touch(d, cmd, img, true, lay);
}

static struct shadow_pool *get_or_create_shadow_pool_locked(struct dev_dispatch *d, uint32_t family) {
    for (struct shadow_pool *sp = d->shadow_pools; sp; sp = sp->next) {
        if (sp->family == family) return sp;
    }
    if (!d->create_cmd_pool || !d->destroy_cmd_pool || !d->alloc_cmd_bufs || !d->create_fence
        || !d->destroy_fence || !d->get_fence_status || !d->reset_fences || !d->reset_cmd_buf
        || !d->begin_cmd_buf || !d->end_cmd_buf || !d->cmd_pipeline_barrier
        || !d->cmd_copy_image || !d->queue_submit) {
        return NULL;
    }
    struct shadow_pool *sp = calloc(1, sizeof(*sp));
    if (!sp) return NULL;
    sp->family = family;
    VkCommandPoolCreateInfo pci = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
        .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
        .queueFamilyIndex = family,
    };
    if (d->create_cmd_pool(d->dev, &pci, NULL, &sp->pool) != VK_SUCCESS) {
        free(sp);
        return NULL;
    }
    VkCommandBufferAllocateInfo ai = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        .commandPool = sp->pool,
        .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
        .commandBufferCount = CRANVR_SHADOW_RING,
    };
    if (d->alloc_cmd_bufs(d->dev, &ai, sp->cmds) != VK_SUCCESS) {
        d->destroy_cmd_pool(d->dev, sp->pool, NULL);
        free(sp);
        return NULL;
    }
    VkFenceCreateInfo fci = { .sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO };
    for (uint32_t i = 0; i < CRANVR_SHADOW_RING; i++) {
        if (d->create_fence(d->dev, &fci, NULL, &sp->fences[i]) != VK_SUCCESS) {
            for (uint32_t j = 0; j < i; j++) {
                d->destroy_fence(d->dev, sp->fences[j], NULL);
            }
            d->destroy_cmd_pool(d->dev, sp->pool, NULL);
            free(sp);
            return NULL;
        }
    }
    sp->next = d->shadow_pools;
    d->shadow_pools = sp;
    return sp;
}

static bool acquire_shadow_ring_slot_locked(struct dev_dispatch *d, struct shadow_pool *sp,
                                            const bool reserved[CRANVR_SHADOW_RING],
                                            uint32_t *out_idx) {
    for (uint32_t off = 0; off < CRANVR_SHADOW_RING; off++) {
        uint32_t i = (sp->cursor + off) % CRANVR_SHADOW_RING;
        if (reserved[i] || sp->unusable[i]) continue;
        if (sp->armed[i]) {
            VkResult st = d->get_fence_status(d->dev, sp->fences[i]);
            if (st == VK_NOT_READY) continue;
            if (st != VK_SUCCESS) return false;
            if (d->reset_fences(d->dev, 1, &sp->fences[i]) != VK_SUCCESS) continue;
            sp->armed[i] = false;
        }
        sp->cursor = (i + 1u) % CRANVR_SHADOW_RING;
        *out_idx = i;
        return true;
    }
    return false;
}

struct shadow_copy_item {
    VkImage src_img;
    VkImage shadow_img;
    VkImageLayout src_layout;
    VkImageLayout shadow_layout;
    uint32_t width;
    uint32_t height;
    uint32_t slot_id;
};

struct shadow_sim_state {
    bool touched[CRANVR_MAX_SLOTS];
    VkImage src_img[CRANVR_MAX_SLOTS];
    VkImageLayout src_layout[CRANVR_MAX_SLOTS];
    VkImageLayout shadow_layout[CRANVR_MAX_SLOTS];
};

static void init_sim_state_locked(struct dev_dispatch *d, struct shadow_sim_state *sim) {
    memset(sim, 0, sizeof(*sim));
    for (uint32_t s = 0; s < CRANVR_MAX_SLOTS; s++) {
        struct tracked_img *im = d->shadow_slots[s];
        if (im) {
            sim->src_img[s] = im->img;
            sim->src_layout[s] = im->current_layout;
            sim->shadow_layout[s] = im->shadow_layout;
        }
    }
}

static void commit_sim_state_locked(struct dev_dispatch *d, const struct shadow_sim_state *sim,
                                    bool commit_shadow) {
    for (uint32_t s = 0; s < CRANVR_MAX_SLOTS; s++) {
        if (!sim->touched[s]) continue;
        struct tracked_img *im = d->shadow_slots[s];
        if (!im || !im->uses_shadow || im->img != sim->src_img[s]) continue;
        im->current_layout = sim->src_layout[s];
        if (commit_shadow) {
            im->shadow_layout = sim->shadow_layout[s];
        }
    }
}

static uint32_t collect_dirty_for_cmd_list_locked(struct dev_dispatch *d, uint32_t cmd_count,
                                                  const VkCommandBuffer *cmds,
                                                  const VkCommandBufferSubmitInfo *cmd_infos,
                                                  struct shadow_sim_state *sim,
                                                  struct shadow_copy_item out[CRANVR_MAX_SLOTS]) {
    uint32_t dirty_mask = 0;
    VkImageLayout latest_layout[CRANVR_MAX_SLOTS];
    bool has_latest[CRANVR_MAX_SLOTS];
    memset(has_latest, 0, sizeof(has_latest));

    for (uint32_t i = 0; i < cmd_count; i++) {
        VkCommandBuffer cb = cmds ? cmds[i] : cmd_infos[i].commandBuffer;
        struct tracked_cmd *c = find_or_add_cmd_locked(d, cb, VK_NULL_HANDLE, false);
        if (!c || c->dirty_slot_mask == 0) continue;
        for (uint32_t s = 0; s < CRANVR_MAX_SLOTS; s++) {
            if (!(c->dirty_slot_mask & (1u << s))) continue;
            struct tracked_img *im = d->shadow_slots[s];
            if (!im || !im->uses_shadow || im->shadow_img == VK_NULL_HANDLE) continue;
            /* Match exact image handle so a CB recorded before slot reassignment cannot copy a
             * newly bound image using the previous image's layout. */
            if (c->slot_img[s] != im->img) continue;
            dirty_mask |= (1u << s);
            if (c->slot_layout_valid[s]) {
                latest_layout[s] = c->slot_layout[s];
                has_latest[s] = true;
            }
        }
    }
    uint32_t n = 0;
    for (uint32_t s = 0; s < CRANVR_MAX_SLOTS; s++) {
        if (!(dirty_mask & (1u << s))) continue;
        struct tracked_img *im = d->shadow_slots[s];
        if (!im || !im->uses_shadow || im->shadow_img == VK_NULL_HANDLE) continue;
        if (has_latest[s]) sim->src_layout[s] = latest_layout[s];
        VkImageLayout src_lay = sim->src_layout[s];
        if (src_lay == VK_IMAGE_LAYOUT_UNDEFINED || src_lay == VK_IMAGE_LAYOUT_PREINITIALIZED) {
            src_lay = VK_IMAGE_LAYOUT_GENERAL;
        }
        out[n].src_img = im->img;
        out[n].shadow_img = im->shadow_img;
        out[n].src_layout = src_lay;
        out[n].shadow_layout = sim->shadow_layout[s];
        out[n].width = im->width;
        out[n].height = im->height;
        out[n].slot_id = s;
        sim->touched[s] = true;
        sim->shadow_layout[s] = VK_IMAGE_LAYOUT_GENERAL;
        n++;
    }
    return n;
}

static bool record_shadow_cb_locked(struct dev_dispatch *d, VkCommandBuffer cb,
                                    uint32_t item_count, const struct shadow_copy_item *items) {
    if (d->reset_cmd_buf(cb, 0) != VK_SUCCESS) return false;
    VkCommandBufferBeginInfo bi = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
        .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
    };
    if (d->begin_cmd_buf(cb, &bi) != VK_SUCCESS) return false;
    for (uint32_t i = 0; i < item_count; i++) {
        const struct shadow_copy_item *it = &items[i];
        VkImageMemoryBarrier pre[2] = {
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
                .dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT,
                .oldLayout = it->src_layout,
                .newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = it->src_img,
                .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
            },
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = VK_ACCESS_MEMORY_READ_BIT,
                .dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
                .oldLayout = it->shadow_layout,
                .newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = it->shadow_img,
                .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
            },
        };
        d->cmd_pipeline_barrier(cb, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                                VK_PIPELINE_STAGE_TRANSFER_BIT, 0,
                                0, NULL, 0, NULL, 2, pre);

        VkImageCopy region = {
            .srcSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 },
            .srcOffset = { 0, 0, 0 },
            .dstSubresource = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1 },
            .dstOffset = { 0, 0, 0 },
            .extent = { it->width, it->height, 1 },
        };
        d->cmd_copy_image(cb, it->src_img, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                          it->shadow_img, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &region);

        VkImageMemoryBarrier post[2] = {
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = VK_ACCESS_TRANSFER_READ_BIT,
                .dstAccessMask = VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT,
                .oldLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                .newLayout = it->src_layout,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = it->src_img,
                .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
            },
            {
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
                .dstAccessMask = VK_ACCESS_MEMORY_READ_BIT,
                .oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = it->shadow_img,
                .subresourceRange = { VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1 },
            },
        };
        d->cmd_pipeline_barrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT,
                                VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, 0,
                                0, NULL, 0, NULL, 2, post);
    }
    return d->end_cmd_buf(cb) == VK_SUCCESS;
}

static void arm_ring_fences_after_submit_locked(struct dev_dispatch *d, VkQueue q,
                                                struct shadow_pool *sp,
                                                const uint32_t *used_slots, uint32_t used_count,
                                                bool direct_fence_used) {
    for (uint32_t k = 0; k < used_count; k++) {
        uint32_t idx = used_slots[k];
        if (direct_fence_used && k == 0) {
            sp->armed[idx] = true;
            continue;
        }
        if (d->queue_submit(q, 0, NULL, sp->fences[idx]) == VK_SUCCESS) {
            sp->armed[idx] = true;
        } else {
            /* Never reset a CB whose completion cannot be observed safely. */
            sp->unusable[idx] = true;
        }
    }
}

#define CRANVR_INLINE_SUBMITS 4u
#define CRANVR_INLINE_CMDS    16u

static VkResult layer_queue_submit(VkQueue q, uint32_t count, const VkSubmitInfo *submits,
                                   VkFence fence) {
    struct dev_dispatch *d = find_dev(q, false);
    if (!d) return VK_SUCCESS;
    if (atomic_load_explicit(&d->shadow_active_count, memory_order_acquire) == 0
        || count == 0 || !submits) {
        return d->queue_submit(q, count, submits, fence);
    }

    pthread_mutex_lock(&d->shadow_submit_mu);
    uint32_t qfam = 0;
    struct shadow_sim_state sim;
    pthread_mutex_lock(&d->mu);
    bool have_qfam = lookup_queue_family_locked(d, q, &qfam);
    init_sim_state_locked(d, &sim);

    struct shadow_copy_item stack_items[CRANVR_INLINE_SUBMITS * CRANVR_MAX_SLOTS];
    uint32_t stack_counts[CRANVR_INLINE_SUBMITS];
    struct shadow_copy_item *heap_items = NULL;
    uint32_t *heap_counts = NULL;
    struct shadow_copy_item *per_submit_items = NULL;
    uint32_t *per_submit_counts = NULL;
    bool any_dirty = false;
    if (have_qfam) {
        if (count <= CRANVR_INLINE_SUBMITS) {
            per_submit_items = stack_items;
            per_submit_counts = stack_counts;
            memset(stack_counts, 0, count * sizeof(*stack_counts));
        } else {
            heap_items = calloc(count, sizeof(*heap_items) * CRANVR_MAX_SLOTS);
            heap_counts = calloc(count, sizeof(*heap_counts));
            per_submit_items = heap_items;
            per_submit_counts = heap_counts;
        }
        if (per_submit_items && per_submit_counts) {
            for (uint32_t i = 0; i < count; i++) {
                if (submits[i].commandBufferCount == 0 || !submits[i].pCommandBuffers) continue;
                if (has_device_group_cmd_masks(submits[i].pNext)) continue;
                uint32_t n = collect_dirty_for_cmd_list_locked(
                    d, submits[i].commandBufferCount, submits[i].pCommandBuffers, NULL,
                    &sim, &per_submit_items[i * CRANVR_MAX_SLOTS]);
                per_submit_counts[i] = n;
                if (n > 0) any_dirty = true;
            }
        }
    }
    pthread_mutex_unlock(&d->mu);

    if (!any_dirty) {
        free(heap_items);
        free(heap_counts);
        pthread_mutex_unlock(&d->shadow_submit_mu);
        return d->queue_submit(q, count, submits, fence);
    }

    struct shadow_pool *sp = get_or_create_shadow_pool_locked(d, qfam);
    VkSubmitInfo stack_mod_submits[CRANVR_INLINE_SUBMITS];
    VkCommandBuffer stack_mod_cmds[CRANVR_INLINE_SUBMITS][CRANVR_INLINE_CMDS];
    VkCommandBuffer *stack_heap_cmds[CRANVR_INLINE_SUBMITS];
    VkSubmitInfo *heap_mod_submits = NULL;
    VkCommandBuffer **heap_cmd_lists = NULL;
    VkSubmitInfo *mod_submits = NULL;
    VkCommandBuffer **mod_cmd_lists = NULL;
    if (sp) {
        if (count <= CRANVR_INLINE_SUBMITS) {
            mod_submits = stack_mod_submits;
            mod_cmd_lists = stack_heap_cmds;
            memset(stack_heap_cmds, 0, count * sizeof(*stack_heap_cmds));
        } else {
            heap_mod_submits = calloc(count, sizeof(*heap_mod_submits));
            heap_cmd_lists = calloc(count, sizeof(*heap_cmd_lists));
            mod_submits = heap_mod_submits;
            mod_cmd_lists = heap_cmd_lists;
        }
    }
    uint32_t used_slots[CRANVR_SHADOW_RING];
    uint32_t used_count = 0;
    bool reserved[CRANVR_SHADOW_RING];
    memset(reserved, 0, sizeof(reserved));
    bool build_ok = (sp != NULL && mod_submits != NULL && mod_cmd_lists != NULL);

    if (build_ok) {
        memcpy(mod_submits, submits, count * sizeof(*mod_submits));
        for (uint32_t i = 0; i < count; i++) {
            if (per_submit_counts[i] == 0) continue;
            uint32_t ridx = 0;
            if (used_count >= CRANVR_SHADOW_RING
                || !acquire_shadow_ring_slot_locked(d, sp, reserved, &ridx)
                || !record_shadow_cb_locked(d, sp->cmds[ridx], per_submit_counts[i],
                                            &per_submit_items[i * CRANVR_MAX_SLOTS])) {
                build_ok = false;
                break;
            }
            reserved[ridx] = true;
            used_slots[used_count++] = ridx;

            uint32_t orig_n = submits[i].commandBufferCount;
            VkCommandBuffer *arr = NULL;
            if (count <= CRANVR_INLINE_SUBMITS && orig_n < CRANVR_INLINE_CMDS) {
                arr = stack_mod_cmds[i];
            } else {
                arr = calloc((size_t)orig_n + 1u, sizeof(*arr));
                if (!arr) {
                    build_ok = false;
                    break;
                }
                mod_cmd_lists[i] = arr;
            }
            memcpy(arr, submits[i].pCommandBuffers, orig_n * sizeof(*arr));
            arr[orig_n] = sp->cmds[ridx];
            mod_submits[i].commandBufferCount = orig_n + 1u;
            mod_submits[i].pCommandBuffers = arr;
        }
    }

    VkResult rc;
    if (build_ok && used_count > 0) {
        bool direct_fence = (fence == VK_NULL_HANDLE && used_count == 1);
        VkFence submit_fence = direct_fence ? sp->fences[used_slots[0]] : fence;
        rc = d->queue_submit(q, count, mod_submits, submit_fence);
        if (rc == VK_SUCCESS) {
            pthread_mutex_lock(&d->mu);
            commit_sim_state_locked(d, &sim, true);
            pthread_mutex_unlock(&d->mu);
            arm_ring_fences_after_submit_locked(d, q, sp, used_slots, used_count, direct_fence);
        }
    } else {
        rc = d->queue_submit(q, count, submits, fence);
        if (rc == VK_SUCCESS) {
            /* Source image transitions executed on GPU even though shadow copy was skipped. */
            pthread_mutex_lock(&d->mu);
            commit_sim_state_locked(d, &sim, false);
            pthread_mutex_unlock(&d->mu);
        }
    }

    if (mod_cmd_lists) {
        for (uint32_t i = 0; i < count; i++) free(mod_cmd_lists[i]);
    }
    free(heap_cmd_lists);
    free(heap_mod_submits);
    free(heap_items);
    free(heap_counts);
    pthread_mutex_unlock(&d->shadow_submit_mu);
    return rc;
}

static VkResult layer_queue_submit2_impl(VkQueue q, uint32_t count, const VkSubmitInfo2 *submits,
                                         VkFence fence, bool khr) {
    struct dev_dispatch *d = find_dev(q, false);
    if (!d) return VK_SUCCESS;
    PFN_vkQueueSubmit2 fn = khr ? d->queue_submit2_khr : d->queue_submit2;
    if (atomic_load_explicit(&d->shadow_active_count, memory_order_acquire) == 0
        || count == 0 || !submits) {
        return fn(q, count, submits, fence);
    }

    pthread_mutex_lock(&d->shadow_submit_mu);
    uint32_t qfam = 0;
    struct shadow_sim_state sim;
    pthread_mutex_lock(&d->mu);
    bool have_qfam = lookup_queue_family_locked(d, q, &qfam);
    init_sim_state_locked(d, &sim);

    struct shadow_copy_item stack_items[CRANVR_INLINE_SUBMITS * CRANVR_MAX_SLOTS];
    uint32_t stack_counts[CRANVR_INLINE_SUBMITS];
    struct shadow_copy_item *heap_items = NULL;
    uint32_t *heap_counts = NULL;
    struct shadow_copy_item *per_submit_items = NULL;
    uint32_t *per_submit_counts = NULL;
    bool any_dirty = false;
    if (have_qfam) {
        if (count <= CRANVR_INLINE_SUBMITS) {
            per_submit_items = stack_items;
            per_submit_counts = stack_counts;
            memset(stack_counts, 0, count * sizeof(*stack_counts));
        } else {
            heap_items = calloc(count, sizeof(*heap_items) * CRANVR_MAX_SLOTS);
            heap_counts = calloc(count, sizeof(*heap_counts));
            per_submit_items = heap_items;
            per_submit_counts = heap_counts;
        }
        if (per_submit_items && per_submit_counts) {
            for (uint32_t i = 0; i < count; i++) {
                if (submits[i].commandBufferInfoCount == 0 || !submits[i].pCommandBufferInfos) continue;
                uint32_t n = collect_dirty_for_cmd_list_locked(
                    d, submits[i].commandBufferInfoCount, NULL, submits[i].pCommandBufferInfos,
                    &sim, &per_submit_items[i * CRANVR_MAX_SLOTS]);
                per_submit_counts[i] = n;
                if (n > 0) any_dirty = true;
            }
        }
    }
    pthread_mutex_unlock(&d->mu);

    if (!any_dirty) {
        free(heap_items);
        free(heap_counts);
        pthread_mutex_unlock(&d->shadow_submit_mu);
        return fn(q, count, submits, fence);
    }

    struct shadow_pool *sp = get_or_create_shadow_pool_locked(d, qfam);
    VkSubmitInfo2 stack_mod_submits[CRANVR_INLINE_SUBMITS];
    VkCommandBufferSubmitInfo stack_mod_cmds[CRANVR_INLINE_SUBMITS][CRANVR_INLINE_CMDS];
    VkCommandBufferSubmitInfo *stack_heap_cmds[CRANVR_INLINE_SUBMITS];
    VkSubmitInfo2 *heap_mod_submits = NULL;
    VkCommandBufferSubmitInfo **heap_cmd_lists = NULL;
    VkSubmitInfo2 *mod_submits = NULL;
    VkCommandBufferSubmitInfo **mod_cmd_lists = NULL;
    if (sp) {
        if (count <= CRANVR_INLINE_SUBMITS) {
            mod_submits = stack_mod_submits;
            mod_cmd_lists = stack_heap_cmds;
            memset(stack_heap_cmds, 0, count * sizeof(*stack_heap_cmds));
        } else {
            heap_mod_submits = calloc(count, sizeof(*heap_mod_submits));
            heap_cmd_lists = calloc(count, sizeof(*heap_cmd_lists));
            mod_submits = heap_mod_submits;
            mod_cmd_lists = heap_cmd_lists;
        }
    }
    uint32_t used_slots[CRANVR_SHADOW_RING];
    uint32_t used_count = 0;
    bool reserved[CRANVR_SHADOW_RING];
    memset(reserved, 0, sizeof(reserved));
    bool build_ok = (sp != NULL && mod_submits != NULL && mod_cmd_lists != NULL);

    if (build_ok) {
        memcpy(mod_submits, submits, count * sizeof(*mod_submits));
        for (uint32_t i = 0; i < count; i++) {
            if (per_submit_counts[i] == 0) continue;
            uint32_t ridx = 0;
            if (used_count >= CRANVR_SHADOW_RING
                || !acquire_shadow_ring_slot_locked(d, sp, reserved, &ridx)
                || !record_shadow_cb_locked(d, sp->cmds[ridx], per_submit_counts[i],
                                            &per_submit_items[i * CRANVR_MAX_SLOTS])) {
                build_ok = false;
                break;
            }
            reserved[ridx] = true;
            used_slots[used_count++] = ridx;

            uint32_t orig_n = submits[i].commandBufferInfoCount;
            VkCommandBufferSubmitInfo *arr = NULL;
            if (count <= CRANVR_INLINE_SUBMITS && orig_n < CRANVR_INLINE_CMDS) {
                arr = stack_mod_cmds[i];
            } else {
                arr = calloc((size_t)orig_n + 1u, sizeof(*arr));
                if (!arr) {
                    build_ok = false;
                    break;
                }
                mod_cmd_lists[i] = arr;
            }
            memcpy(arr, submits[i].pCommandBufferInfos, orig_n * sizeof(*arr));
            arr[orig_n].sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO;
            arr[orig_n].pNext = NULL;
            arr[orig_n].commandBuffer = sp->cmds[ridx];
            arr[orig_n].deviceMask = 0;
            mod_submits[i].commandBufferInfoCount = orig_n + 1u;
            mod_submits[i].pCommandBufferInfos = arr;
        }
    }

    VkResult rc;
    if (build_ok && used_count > 0) {
        bool direct_fence = (fence == VK_NULL_HANDLE && used_count == 1);
        VkFence submit_fence = direct_fence ? sp->fences[used_slots[0]] : fence;
        rc = fn(q, count, mod_submits, submit_fence);
        if (rc == VK_SUCCESS) {
            pthread_mutex_lock(&d->mu);
            commit_sim_state_locked(d, &sim, true);
            pthread_mutex_unlock(&d->mu);
            arm_ring_fences_after_submit_locked(d, q, sp, used_slots, used_count, direct_fence);
        }
    } else {
        rc = fn(q, count, submits, fence);
        if (rc == VK_SUCCESS) {
            pthread_mutex_lock(&d->mu);
            commit_sim_state_locked(d, &sim, false);
            pthread_mutex_unlock(&d->mu);
        }
    }

    if (mod_cmd_lists) {
        for (uint32_t i = 0; i < count; i++) free(mod_cmd_lists[i]);
    }
    free(heap_cmd_lists);
    free(heap_mod_submits);
    free(heap_items);
    free(heap_counts);
    pthread_mutex_unlock(&d->shadow_submit_mu);
    return rc;
}

static VkResult layer_queue_submit2(VkQueue q, uint32_t count, const VkSubmitInfo2 *submits,
                                    VkFence fence) {
    return layer_queue_submit2_impl(q, count, submits, fence, false);
}

static VkResult layer_queue_submit2_khr(VkQueue q, uint32_t count, const VkSubmitInfo2 *submits,
                                        VkFence fence) {
    return layer_queue_submit2_impl(q, count, submits, fence, true);
}

static VkResult layer_create_instance(const VkInstanceCreateInfo *info,
                                      const VkAllocationCallbacks *alloc, VkInstance *out) {
    VkLayerInstanceCreateInfo *link = (void *)info->pNext;
    while (link && (link->sType != VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO
                    || link->function != VK_LAYER_LINK_INFO)) {
        link = (void *)link->pNext;
    }
    if (!link || !link->u.pLayerInfo) return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr gipa = link->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    link->u.pLayerInfo = link->u.pLayerInfo->pNext;
    PFN_vkCreateInstance create = (PFN_vkCreateInstance)gipa(NULL, "vkCreateInstance");
    if (!create) return VK_ERROR_INITIALIZATION_FAILED;

    struct inst_dispatch *d = calloc(1, sizeof(*d));
    if (!d) return VK_ERROR_OUT_OF_HOST_MEMORY;
    VkResult res = create(info, alloc, out);
    if (res != VK_SUCCESS) {
        free(d);
        return res;
    }
    d->key = dispatch_key(*out);
    d->instance = *out;
    d->api_version = (info->pApplicationInfo && info->pApplicationInfo->apiVersion)
        ? info->pApplicationInfo->apiVersion
        : VK_API_VERSION_1_0;
    for (uint32_t i = 0; i < info->enabledExtensionCount; i++) {
        if (!info->ppEnabledExtensionNames[i]) continue;
        if (!strcmp(info->ppEnabledExtensionNames[i], VK_EXT_DEBUG_UTILS_EXTENSION_NAME)) {
            d->debug_utils_enabled = true;
        } else if (!strcmp(info->ppEnabledExtensionNames[i],
                           VK_KHR_EXTERNAL_MEMORY_CAPABILITIES_EXTENSION_NAME)) {
            d->ext_mem_caps_enabled = true;
        }
    }
    d->gipa = gipa;
    d->destroy_instance = (PFN_vkDestroyInstance)gipa(*out, "vkDestroyInstance");
    d->get_phys_props = (PFN_vkGetPhysicalDeviceProperties)gipa(*out, "vkGetPhysicalDeviceProperties");
    d->get_mem_props = (PFN_vkGetPhysicalDeviceMemoryProperties)gipa(*out, "vkGetPhysicalDeviceMemoryProperties");
    d->get_img_fmt_props2 = (PFN_vkGetPhysicalDeviceImageFormatProperties2)gipa(
        *out, "vkGetPhysicalDeviceImageFormatProperties2");
    d->get_img_fmt_props2_khr = (PFN_vkGetPhysicalDeviceImageFormatProperties2KHR)gipa(
        *out, "vkGetPhysicalDeviceImageFormatProperties2KHR");
    d->enum_dev_exts = (PFN_vkEnumerateDeviceExtensionProperties)gipa(*out, "vkEnumerateDeviceExtensionProperties");
    d->set_debug_name = (PFN_vkSetDebugUtilsObjectNameEXT)gipa(*out, "vkSetDebugUtilsObjectNameEXT");
    pthread_mutex_lock(&g_tables_mu);
    d->next = g_insts;
    g_insts = d;
    pthread_mutex_unlock(&g_tables_mu);
    return res;
}

static void layer_destroy_instance(VkInstance inst, const VkAllocationCallbacks *alloc) {
    struct inst_dispatch *d = find_inst(inst, true);
    if (!d) return;
    if (d->destroy_instance) d->destroy_instance(inst, alloc);
    free(d);
}

static bool has_ext_name(const char *const *names, uint32_t count, const char *target) {
    for (uint32_t i = 0; i < count; i++) {
        if (names[i] && !strcmp(names[i], target)) return true;
    }
    return false;
}

static bool phys_supports_ext(const VkExtensionProperties *props, uint32_t count, const char *target) {
    for (uint32_t i = 0; i < count; i++) {
        if (!strcmp(props[i].extensionName, target)) return true;
    }
    return false;
}

static bool phys_is_venus_with_opaque_fd(struct inst_dispatch *d, VkPhysicalDevice phys) {
    if (!d || !d->get_phys_props || !d->enum_dev_exts) return false;
    pthread_mutex_lock(&g_tables_mu);
    for (uint32_t i = 0; i < d->venus_cache_count; i++) {
        if (d->venus_cache_phys[i] == phys) {
            bool cached = d->venus_cache_val[i] == 2;
            pthread_mutex_unlock(&g_tables_mu);
            return cached;
        }
    }
    pthread_mutex_unlock(&g_tables_mu);

    VkPhysicalDeviceProperties pd;
    memset(&pd, 0, sizeof(pd));
    d->get_phys_props(phys, &pd);
    bool ok = false;
    if (strncmp(pd.deviceName, "Virtio-GPU Venus", 16) == 0) {
        uint32_t ext_count = 0;
        if (d->enum_dev_exts(phys, NULL, &ext_count, NULL) == VK_SUCCESS && ext_count > 0) {
            VkExtensionProperties *exts = calloc(ext_count, sizeof(*exts));
            if (exts) {
                ok = d->enum_dev_exts(phys, NULL, &ext_count, exts) == VK_SUCCESS
                     && phys_supports_ext(exts, ext_count, VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME);
                free(exts);
            }
        }
    }

    pthread_mutex_lock(&g_tables_mu);
    bool exists = false;
    for (uint32_t i = 0; i < d->venus_cache_count; i++) {
        if (d->venus_cache_phys[i] == phys) {
            exists = true;
            break;
        }
    }
    if (!exists && d->venus_cache_count < MAX_CACHED_PHYS) {
        d->venus_cache_phys[d->venus_cache_count] = phys;
        d->venus_cache_val[d->venus_cache_count] = ok ? 2 : 1;
        d->venus_cache_count++;
    }
    pthread_mutex_unlock(&g_tables_mu);
    return ok;
}

static VkResult layer_get_img_fmt_props2_common(
    VkPhysicalDevice phys,
    const VkPhysicalDeviceImageFormatInfo2 *info,
    VkImageFormatProperties2 *props,
    bool khr
) {
    struct inst_dispatch *d = find_inst(phys, false);
    if (!d) return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetPhysicalDeviceImageFormatProperties2 next = khr
        ? (d->get_img_fmt_props2_khr ? d->get_img_fmt_props2_khr : d->get_img_fmt_props2)
        : (d->get_img_fmt_props2 ? d->get_img_fmt_props2 : d->get_img_fmt_props2_khr);
    if (!next) return VK_ERROR_EXTENSION_NOT_PRESENT;

    VkResult res = next(phys, info, props);
    if (res != VK_ERROR_FORMAT_NOT_SUPPORTED || !info || !props) {
        return res;
    }
    if (info->tiling != VK_IMAGE_TILING_OPTIMAL && info->tiling != VK_IMAGE_TILING_LINEAR) {
        return res;
    }
    const VkPhysicalDeviceExternalImageFormatInfo *ext_in = NULL;
    const VkImageFormatListCreateInfo *fmt_list_in = NULL;
    const VkImageStencilUsageCreateInfo *stencil_in = NULL;
    bool unsupported_prefix = false;
    for (const VkBaseInStructure *s = (const VkBaseInStructure *)info->pNext; s; s = s->pNext) {
        if (s->sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_EXTERNAL_IMAGE_FORMAT_INFO) {
            ext_in = (const VkPhysicalDeviceExternalImageFormatInfo *)s;
            break;
        } else if (s->sType == VK_STRUCTURE_TYPE_IMAGE_FORMAT_LIST_CREATE_INFO) {
            fmt_list_in = (const VkImageFormatListCreateInfo *)s;
        } else if (s->sType == VK_STRUCTURE_TYPE_IMAGE_STENCIL_USAGE_CREATE_INFO) {
            stencil_in = (const VkImageStencilUsageCreateInfo *)s;
        } else {
            unsupported_prefix = true;
        }
    }
    if (!ext_in || unsupported_prefix
        || ext_in->handleType != VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT) {
        return res;
    }
    if (!phys_is_venus_with_opaque_fd(d, phys)) {
        return res;
    }

    // Mesa Venus rejects OPTIMAL/LINEAR + OPAQUE_FD_BIT during format queries on NVIDIA hosts
    // even though vkCreateImage + vkAllocateMemory(OPAQUE_FD_BIT) + vkGetMemoryFdKHR +
    // cross-device import succeed natively. Re-query the non-external format and expose
    // OPAQUE_FD_BIT only when the underlying image format itself is supported.
    VkImageFormatListCreateInfo fmt_list_copy;
    VkImageStencilUsageCreateInfo stencil_copy;
    const void *base_next = ext_in->pNext;
    if (stencil_in) {
        stencil_copy = *stencil_in;
        stencil_copy.pNext = base_next;
        base_next = &stencil_copy;
    }
    if (fmt_list_in) {
        fmt_list_copy = *fmt_list_in;
        fmt_list_copy.pNext = base_next;
        base_next = &fmt_list_copy;
    }
    VkPhysicalDeviceImageFormatInfo2 base_info = *info;
    base_info.pNext = base_next;

    VkResult base_res = next(phys, &base_info, props);
    if (base_res != VK_SUCCESS) {
        return base_res;
    }
    for (VkBaseOutStructure *s = (VkBaseOutStructure *)props->pNext; s; s = s->pNext) {
        if (s->sType == VK_STRUCTURE_TYPE_EXTERNAL_IMAGE_FORMAT_PROPERTIES) {
            VkExternalImageFormatProperties *ep = (VkExternalImageFormatProperties *)s;
            ep->externalMemoryProperties.externalMemoryFeatures =
                VK_EXTERNAL_MEMORY_FEATURE_DEDICATED_ONLY_BIT
                | VK_EXTERNAL_MEMORY_FEATURE_EXPORTABLE_BIT
                | VK_EXTERNAL_MEMORY_FEATURE_IMPORTABLE_BIT;
            ep->externalMemoryProperties.exportFromImportedHandleTypes =
                VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
            ep->externalMemoryProperties.compatibleHandleTypes =
                VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT;
        }
    }
    return VK_SUCCESS;
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_get_img_fmt_props2(
    VkPhysicalDevice phys,
    const VkPhysicalDeviceImageFormatInfo2 *info,
    VkImageFormatProperties2 *props
) {
    return layer_get_img_fmt_props2_common(phys, info, props, false);
}

static VKAPI_ATTR VkResult VKAPI_CALL layer_get_img_fmt_props2_khr(
    VkPhysicalDevice phys,
    const VkPhysicalDeviceImageFormatInfo2 *info,
    VkImageFormatProperties2 *props
) {
    return layer_get_img_fmt_props2_common(phys, info, props, true);
}

static VkResult layer_create_device(VkPhysicalDevice phys, const VkDeviceCreateInfo *info,
                                    const VkAllocationCallbacks *alloc, VkDevice *out) {
    VkLayerDeviceCreateInfo *link = (void *)info->pNext;
    while (link && (link->sType != VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO
                    || link->function != VK_LAYER_LINK_INFO)) {
        link = (void *)link->pNext;
    }
    struct inst_dispatch *parent = find_inst(phys, false);
    if (!link || !link->u.pLayerInfo || !parent) return VK_ERROR_INITIALIZATION_FAILED;
    PFN_vkGetInstanceProcAddr gipa = link->u.pLayerInfo->pfnNextGetInstanceProcAddr;
    PFN_vkGetDeviceProcAddr gdpa = link->u.pLayerInfo->pfnNextGetDeviceProcAddr;
    link->u.pLayerInfo = link->u.pLayerInfo->pNext;
    PFN_vkCreateDevice create = (PFN_vkCreateDevice)gipa(parent->instance, "vkCreateDevice");
    if (!create || !gdpa) return VK_ERROR_INITIALIZATION_FAILED;

    /* Ensure VK_KHR_external_memory_fd is enabled for shadow export when the ICD supports it
     * and the application did not request it (e.g. Mesa Venus rejecting optimal sharing). */
    VkDeviceCreateInfo mod_info = *info;
    const char **mod_exts = NULL;
    if (slot_socket_path() && parent->enum_dev_exts
        && (parent->api_version >= VK_API_VERSION_1_1 || parent->ext_mem_caps_enabled)
        && !has_ext_name(info->ppEnabledExtensionNames, info->enabledExtensionCount,
                         VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME)) {
        uint32_t prop_count = 0;
        if (parent->enum_dev_exts(phys, NULL, &prop_count, NULL) == VK_SUCCESS && prop_count > 0) {
            VkExtensionProperties *props = calloc(prop_count, sizeof(*props));
            if (props && parent->enum_dev_exts(phys, NULL, &prop_count, props) == VK_SUCCESS) {
                bool add_fd = phys_supports_ext(props, prop_count, VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME);
                bool add_ext_mem = add_fd && parent->api_version < VK_API_VERSION_1_1
                    && !has_ext_name(info->ppEnabledExtensionNames, info->enabledExtensionCount,
                                     VK_KHR_EXTERNAL_MEMORY_EXTENSION_NAME)
                    && phys_supports_ext(props, prop_count, VK_KHR_EXTERNAL_MEMORY_EXTENSION_NAME);
                if (add_fd) {
                    uint32_t extra = 1u + (add_ext_mem ? 1u : 0u);
                    mod_exts = calloc((size_t)info->enabledExtensionCount + extra, sizeof(*mod_exts));
                    if (mod_exts) {
                        for (uint32_t i = 0; i < info->enabledExtensionCount; i++) {
                            mod_exts[i] = info->ppEnabledExtensionNames[i];
                        }
                        uint32_t pos = info->enabledExtensionCount;
                        if (add_ext_mem) mod_exts[pos++] = VK_KHR_EXTERNAL_MEMORY_EXTENSION_NAME;
                        mod_exts[pos++] = VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME;
                        mod_info.enabledExtensionCount = pos;
                        mod_info.ppEnabledExtensionNames = mod_exts;
                    }
                }
            }
            free(props);
        }
    }

    struct dev_dispatch *d = calloc(1, sizeof(*d));
    if (!d) {
        free(mod_exts);
        return VK_ERROR_OUT_OF_HOST_MEMORY;
    }
    VkResult res = create(phys, &mod_info, alloc, out);
    free(mod_exts);
    if (res != VK_SUCCESS) {
        free(d);
        return res;
    }
    d->key = dispatch_key(*out);
    d->dev = *out;
    d->inst = parent;
    if (parent->get_mem_props) parent->get_mem_props(phys, &d->mem_props);
    d->gdpa = gdpa;
    d->destroy_device = (PFN_vkDestroyDevice)gdpa(*out, "vkDestroyDevice");
    d->dev_wait_idle = (PFN_vkDeviceWaitIdle)gdpa(*out, "vkDeviceWaitIdle");
    d->get_dev_queue = (PFN_vkGetDeviceQueue)gdpa(*out, "vkGetDeviceQueue");
    d->get_dev_queue2 = (PFN_vkGetDeviceQueue2)gdpa(*out, "vkGetDeviceQueue2");
    d->create_image = (PFN_vkCreateImage)gdpa(*out, "vkCreateImage");
    d->destroy_image = (PFN_vkDestroyImage)gdpa(*out, "vkDestroyImage");
    d->get_img_reqs = (PFN_vkGetImageMemoryRequirements)gdpa(*out, "vkGetImageMemoryRequirements");
    d->alloc_mem = (PFN_vkAllocateMemory)gdpa(*out, "vkAllocateMemory");
    d->free_mem = (PFN_vkFreeMemory)gdpa(*out, "vkFreeMemory");
    d->bind_img_mem = (PFN_vkBindImageMemory)gdpa(*out, "vkBindImageMemory");
    d->bind_img_mem2 = (PFN_vkBindImageMemory2)gdpa(*out, "vkBindImageMemory2");
    d->bind_img_mem2_khr = (PFN_vkBindImageMemory2KHR)gdpa(*out, "vkBindImageMemory2KHR");
    d->get_img_layout = (PFN_vkGetImageSubresourceLayout)gdpa(*out, "vkGetImageSubresourceLayout");
    d->get_mem_fd = (PFN_vkGetMemoryFdKHR)gdpa(*out, "vkGetMemoryFdKHR");
    d->set_debug_name = (PFN_vkSetDebugUtilsObjectNameEXT)gdpa(*out, "vkSetDebugUtilsObjectNameEXT");
    if (!d->set_debug_name) d->set_debug_name = parent->set_debug_name;
    d->create_img_view = (PFN_vkCreateImageView)gdpa(*out, "vkCreateImageView");
    d->destroy_img_view = (PFN_vkDestroyImageView)gdpa(*out, "vkDestroyImageView");
    d->create_fb = (PFN_vkCreateFramebuffer)gdpa(*out, "vkCreateFramebuffer");
    d->destroy_fb = (PFN_vkDestroyFramebuffer)gdpa(*out, "vkDestroyFramebuffer");
    d->create_rp = (PFN_vkCreateRenderPass)gdpa(*out, "vkCreateRenderPass");
    d->create_rp2 = (PFN_vkCreateRenderPass2)gdpa(*out, "vkCreateRenderPass2");
    d->create_rp2_khr = (PFN_vkCreateRenderPass2KHR)gdpa(*out, "vkCreateRenderPass2KHR");
    d->destroy_rp = (PFN_vkDestroyRenderPass)gdpa(*out, "vkDestroyRenderPass");
    d->create_cmd_pool = (PFN_vkCreateCommandPool)gdpa(*out, "vkCreateCommandPool");
    d->destroy_cmd_pool = (PFN_vkDestroyCommandPool)gdpa(*out, "vkDestroyCommandPool");
    d->reset_cmd_pool = (PFN_vkResetCommandPool)gdpa(*out, "vkResetCommandPool");
    d->alloc_cmd_bufs = (PFN_vkAllocateCommandBuffers)gdpa(*out, "vkAllocateCommandBuffers");
    d->free_cmd_bufs = (PFN_vkFreeCommandBuffers)gdpa(*out, "vkFreeCommandBuffers");
    d->reset_cmd_buf = (PFN_vkResetCommandBuffer)gdpa(*out, "vkResetCommandBuffer");
    d->begin_cmd_buf = (PFN_vkBeginCommandBuffer)gdpa(*out, "vkBeginCommandBuffer");
    d->end_cmd_buf = (PFN_vkEndCommandBuffer)gdpa(*out, "vkEndCommandBuffer");
    d->cmd_begin_rp = (PFN_vkCmdBeginRenderPass)gdpa(*out, "vkCmdBeginRenderPass");
    d->cmd_begin_rp2 = (PFN_vkCmdBeginRenderPass2)gdpa(*out, "vkCmdBeginRenderPass2");
    d->cmd_begin_rp2_khr = (PFN_vkCmdBeginRenderPass2KHR)gdpa(*out, "vkCmdBeginRenderPass2KHR");
    d->cmd_begin_rendering = (PFN_vkCmdBeginRendering)gdpa(*out, "vkCmdBeginRendering");
    d->cmd_begin_rendering_khr = (PFN_vkCmdBeginRenderingKHR)gdpa(*out, "vkCmdBeginRenderingKHR");
    d->cmd_pipeline_barrier = (PFN_vkCmdPipelineBarrier)gdpa(*out, "vkCmdPipelineBarrier");
    d->cmd_pipeline_barrier2 = (PFN_vkCmdPipelineBarrier2)gdpa(*out, "vkCmdPipelineBarrier2");
    d->cmd_pipeline_barrier2_khr = (PFN_vkCmdPipelineBarrier2KHR)gdpa(*out, "vkCmdPipelineBarrier2KHR");
    d->cmd_copy_image = (PFN_vkCmdCopyImage)gdpa(*out, "vkCmdCopyImage");
    d->cmd_copy_image2 = (PFN_vkCmdCopyImage2)gdpa(*out, "vkCmdCopyImage2");
    d->cmd_copy_image2_khr = (PFN_vkCmdCopyImage2KHR)gdpa(*out, "vkCmdCopyImage2KHR");
    d->cmd_blit_image = (PFN_vkCmdBlitImage)gdpa(*out, "vkCmdBlitImage");
    d->cmd_blit_image2 = (PFN_vkCmdBlitImage2)gdpa(*out, "vkCmdBlitImage2");
    d->cmd_blit_image2_khr = (PFN_vkCmdBlitImage2KHR)gdpa(*out, "vkCmdBlitImage2KHR");
    d->cmd_copy_buf_to_img = (PFN_vkCmdCopyBufferToImage)gdpa(*out, "vkCmdCopyBufferToImage");
    d->cmd_copy_buf_to_img2 = (PFN_vkCmdCopyBufferToImage2)gdpa(*out, "vkCmdCopyBufferToImage2");
    d->cmd_copy_buf_to_img2_khr = (PFN_vkCmdCopyBufferToImage2KHR)gdpa(*out, "vkCmdCopyBufferToImage2KHR");
    d->cmd_clear_color_img = (PFN_vkCmdClearColorImage)gdpa(*out, "vkCmdClearColorImage");
    d->create_fence = (PFN_vkCreateFence)gdpa(*out, "vkCreateFence");
    d->destroy_fence = (PFN_vkDestroyFence)gdpa(*out, "vkDestroyFence");
    d->get_fence_status = (PFN_vkGetFenceStatus)gdpa(*out, "vkGetFenceStatus");
    d->reset_fences = (PFN_vkResetFences)gdpa(*out, "vkResetFences");
    d->queue_submit = (PFN_vkQueueSubmit)gdpa(*out, "vkQueueSubmit");
    d->queue_submit2 = (PFN_vkQueueSubmit2)gdpa(*out, "vkQueueSubmit2");
    d->queue_submit2_khr = (PFN_vkQueueSubmit2KHR)gdpa(*out, "vkQueueSubmit2KHR");

    pthread_mutex_init(&d->slot_io_mu, NULL);
    pthread_mutex_init(&d->shadow_submit_mu, NULL);
    pthread_mutex_init(&d->mu, NULL);
    atomic_init(&d->shadow_active_count, 0u);

    pthread_mutex_lock(&g_tables_mu);
    d->next = g_devs;
    g_devs = d;
    pthread_mutex_unlock(&g_tables_mu);
    return res;
}

static void layer_destroy_device(VkDevice dev, const VkAllocationCallbacks *alloc) {
    struct dev_dispatch *d = find_dev(dev, true);
    if (!d) return;
    if (d->dev_wait_idle) d->dev_wait_idle(dev);

    bool unreg[CRANVR_MAX_SLOTS];
    memset(unreg, 0, sizeof(unreg));
    pthread_mutex_lock(&d->slot_io_mu);
    pthread_mutex_lock(&d->shadow_submit_mu);
    pthread_mutex_lock(&d->mu);
    for (uint32_t b = 0; b < CRANVR_IMG_BUCKETS; b++) {
        while (d->img_buckets[b]) {
            struct tracked_img *im = d->img_buckets[b];
            d->img_buckets[b] = im->next;
            if (im->registered_slot >= 0 && im->registered_slot < (int32_t)CRANVR_MAX_SLOTS) {
                unreg[im->registered_slot] = true;
            }
            if (im->shadow_img != VK_NULL_HANDLE && d->destroy_image) {
                d->destroy_image(dev, im->shadow_img, NULL);
            }
            if (im->shadow_mem != VK_NULL_HANDLE && d->free_mem) {
                d->free_mem(dev, im->shadow_mem, NULL);
            }
            free(im);
        }
    }
    for (uint32_t b = 0; b < CRANVR_VIEW_BUCKETS; b++) {
        while (d->view_buckets[b]) {
            struct tracked_view *v = d->view_buckets[b];
            d->view_buckets[b] = v->next;
            free(v);
        }
    }
    while (d->fbs) {
        struct tracked_fb *fb = d->fbs;
        d->fbs = fb->next;
        free(fb->imgs);
        free(fb);
    }
    while (d->rps) {
        struct tracked_rp *rp = d->rps;
        d->rps = rp->next;
        free(rp->final_layouts);
        free(rp);
    }
    while (d->mems) {
        struct tracked_mem *m = d->mems;
        d->mems = m->next;
        if (m->registered_slot >= 0 && m->registered_slot < (int32_t)CRANVR_MAX_SLOTS) {
            unreg[m->registered_slot] = true;
        }
        free(m);
    }
    for (uint32_t b = 0; b < CRANVR_CMD_BUCKETS; b++) {
        while (d->cmd_buckets[b]) {
            struct tracked_cmd *c = d->cmd_buckets[b];
            d->cmd_buckets[b] = c->next;
            free(c);
        }
    }
    while (d->queues) {
        struct queue_rec *qr = d->queues;
        d->queues = qr->next;
        free(qr);
    }
    memset(d->shadow_slots, 0, sizeof(d->shadow_slots));
    atomic_store_explicit(&d->shadow_active_count, 0u, memory_order_release);
    pthread_mutex_unlock(&d->mu);

    while (d->shadow_pools) {
        struct shadow_pool *sp = d->shadow_pools;
        d->shadow_pools = sp->next;
        for (uint32_t i = 0; i < CRANVR_SHADOW_RING; i++) {
            if (sp->fences[i] != VK_NULL_HANDLE && d->destroy_fence) {
                d->destroy_fence(dev, sp->fences[i], NULL);
            }
        }
        if (sp->pool != VK_NULL_HANDLE && d->destroy_cmd_pool) {
            d->destroy_cmd_pool(dev, sp->pool, NULL);
        }
        free(sp);
    }
    pthread_mutex_unlock(&d->shadow_submit_mu);

    const char *sock = slot_socket_path();
    for (uint32_t i = 0; i < CRANVR_MAX_SLOTS; i++) {
        if (unreg[i]) (void)send_slot_unregister(sock, i);
    }
    pthread_mutex_unlock(&d->slot_io_mu);
    if (d->destroy_device) d->destroy_device(dev, alloc);
    pthread_mutex_destroy(&d->mu);
    pthread_mutex_destroy(&d->shadow_submit_mu);
    pthread_mutex_destroy(&d->slot_io_mu);
    free(d);
}

static PFN_vkVoidFunction intercept_dev(const char *name, PFN_vkVoidFunction next,
                                        bool debug_utils_enabled) {
    if (!strcmp(name, "vkSetDebugUtilsObjectNameEXT")) {
        return (next || debug_utils_enabled)
            ? (PFN_vkVoidFunction)layer_set_debug_utils_object_name
            : NULL;
    }
    if (!next) return NULL;
    if (!strcmp(name, "vkDestroyDevice")) return (PFN_vkVoidFunction)layer_destroy_device;
    if (!strcmp(name, "vkGetDeviceQueue")) return (PFN_vkVoidFunction)layer_get_device_queue;
    if (!strcmp(name, "vkGetDeviceQueue2")) return (PFN_vkVoidFunction)layer_get_device_queue2;
    if (!strcmp(name, "vkCreateImage")) return (PFN_vkVoidFunction)layer_create_image;
    if (!strcmp(name, "vkDestroyImage")) return (PFN_vkVoidFunction)layer_destroy_image;
    if (!strcmp(name, "vkCreateImageView")) return (PFN_vkVoidFunction)layer_create_image_view;
    if (!strcmp(name, "vkDestroyImageView")) return (PFN_vkVoidFunction)layer_destroy_image_view;
    if (!strcmp(name, "vkCreateFramebuffer")) return (PFN_vkVoidFunction)layer_create_framebuffer;
    if (!strcmp(name, "vkDestroyFramebuffer")) return (PFN_vkVoidFunction)layer_destroy_framebuffer;
    if (!strcmp(name, "vkCreateRenderPass")) return (PFN_vkVoidFunction)layer_create_render_pass;
    if (!strcmp(name, "vkCreateRenderPass2")) return (PFN_vkVoidFunction)layer_create_render_pass2;
    if (!strcmp(name, "vkCreateRenderPass2KHR")) return (PFN_vkVoidFunction)layer_create_render_pass2_khr;
    if (!strcmp(name, "vkDestroyRenderPass")) return (PFN_vkVoidFunction)layer_destroy_render_pass;
    if (!strcmp(name, "vkAllocateMemory")) return (PFN_vkVoidFunction)layer_alloc_memory;
    if (!strcmp(name, "vkFreeMemory")) return (PFN_vkVoidFunction)layer_free_memory;
    if (!strcmp(name, "vkBindImageMemory")) return (PFN_vkVoidFunction)layer_bind_image_memory;
    if (!strcmp(name, "vkBindImageMemory2")) return (PFN_vkVoidFunction)layer_bind_image_memory2;
    if (!strcmp(name, "vkBindImageMemory2KHR")) return (PFN_vkVoidFunction)layer_bind_image_memory2_khr;
    if (!strcmp(name, "vkAllocateCommandBuffers")) return (PFN_vkVoidFunction)layer_alloc_cmd_bufs;
    if (!strcmp(name, "vkFreeCommandBuffers")) return (PFN_vkVoidFunction)layer_free_cmd_bufs;
    if (!strcmp(name, "vkResetCommandBuffer")) return (PFN_vkVoidFunction)layer_reset_cmd_buf;
    if (!strcmp(name, "vkBeginCommandBuffer")) return (PFN_vkVoidFunction)layer_begin_cmd_buf;
    if (!strcmp(name, "vkResetCommandPool")) return (PFN_vkVoidFunction)layer_reset_cmd_pool;
    if (!strcmp(name, "vkDestroyCommandPool")) return (PFN_vkVoidFunction)layer_destroy_cmd_pool;
    if (!strcmp(name, "vkCmdBeginRenderPass")) return (PFN_vkVoidFunction)layer_cmd_begin_rp;
    if (!strcmp(name, "vkCmdBeginRenderPass2")) return (PFN_vkVoidFunction)layer_cmd_begin_rp2;
    if (!strcmp(name, "vkCmdBeginRenderPass2KHR")) return (PFN_vkVoidFunction)layer_cmd_begin_rp2_khr;
    if (!strcmp(name, "vkCmdBeginRendering")) return (PFN_vkVoidFunction)layer_cmd_begin_rendering;
    if (!strcmp(name, "vkCmdBeginRenderingKHR")) return (PFN_vkVoidFunction)layer_cmd_begin_rendering_khr;
    if (!strcmp(name, "vkCmdPipelineBarrier")) return (PFN_vkVoidFunction)layer_cmd_pipeline_barrier;
    if (!strcmp(name, "vkCmdPipelineBarrier2")) return (PFN_vkVoidFunction)layer_cmd_pipeline_barrier2;
    if (!strcmp(name, "vkCmdPipelineBarrier2KHR")) return (PFN_vkVoidFunction)layer_cmd_pipeline_barrier2_khr;
    if (!strcmp(name, "vkCmdCopyImage")) return (PFN_vkVoidFunction)layer_cmd_copy_image;
    if (!strcmp(name, "vkCmdCopyImage2")) return (PFN_vkVoidFunction)layer_cmd_copy_image2;
    if (!strcmp(name, "vkCmdCopyImage2KHR")) return (PFN_vkVoidFunction)layer_cmd_copy_image2_khr;
    if (!strcmp(name, "vkCmdBlitImage")) return (PFN_vkVoidFunction)layer_cmd_blit_image;
    if (!strcmp(name, "vkCmdBlitImage2")) return (PFN_vkVoidFunction)layer_cmd_blit_image2;
    if (!strcmp(name, "vkCmdBlitImage2KHR")) return (PFN_vkVoidFunction)layer_cmd_blit_image2_khr;
    if (!strcmp(name, "vkCmdCopyBufferToImage")) return (PFN_vkVoidFunction)layer_cmd_copy_buf_to_img;
    if (!strcmp(name, "vkCmdCopyBufferToImage2")) return (PFN_vkVoidFunction)layer_cmd_copy_buf_to_img2;
    if (!strcmp(name, "vkCmdCopyBufferToImage2KHR")) return (PFN_vkVoidFunction)layer_cmd_copy_buf_to_img2_khr;
    if (!strcmp(name, "vkCmdClearColorImage")) return (PFN_vkVoidFunction)layer_cmd_clear_color_img;
    if (!strcmp(name, "vkQueueSubmit")) return (PFN_vkVoidFunction)layer_queue_submit;
    if (!strcmp(name, "vkQueueSubmit2")) return (PFN_vkVoidFunction)layer_queue_submit2;
    if (!strcmp(name, "vkQueueSubmit2KHR")) return (PFN_vkVoidFunction)layer_queue_submit2_khr;
    return next;
}

__attribute__((visibility("default"))) VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
cranvr_vk_layer_GetDeviceProcAddr(VkDevice dev, const char *name) {
    if (!strcmp(name, "vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)cranvr_vk_layer_GetDeviceProcAddr;
    if (!dev) return NULL;
    struct dev_dispatch *d = find_dev(dev, false);
    if (!d) return NULL;
    return intercept_dev(name, d->gdpa(dev, name), d->inst && d->inst->debug_utils_enabled);
}

__attribute__((visibility("default"))) VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL
cranvr_vk_layer_GetInstanceProcAddr(VkInstance inst, const char *name) {
    if (!strcmp(name, "vkGetInstanceProcAddr")) return (PFN_vkVoidFunction)cranvr_vk_layer_GetInstanceProcAddr;
    if (!strcmp(name, "vkCreateInstance")) return (PFN_vkVoidFunction)layer_create_instance;
    if (!inst) return NULL;
    if (!strcmp(name, "vkGetDeviceProcAddr")) return (PFN_vkVoidFunction)cranvr_vk_layer_GetDeviceProcAddr;
    if (!strcmp(name, "vkCreateDevice")) return (PFN_vkVoidFunction)layer_create_device;
    if (!strcmp(name, "vkDestroyInstance")) return (PFN_vkVoidFunction)layer_destroy_instance;
    struct inst_dispatch *d = find_inst(inst, false);
    if (!d) return NULL;
    if (!strcmp(name, "vkGetPhysicalDeviceImageFormatProperties2")) {
        return d->get_img_fmt_props2 ? (PFN_vkVoidFunction)layer_get_img_fmt_props2 : NULL;
    }
    if (!strcmp(name, "vkGetPhysicalDeviceImageFormatProperties2KHR")) {
        return d->get_img_fmt_props2_khr ? (PFN_vkVoidFunction)layer_get_img_fmt_props2_khr : NULL;
    }
    return intercept_dev(name, d->gipa(inst, name), d->debug_utils_enabled);
}

__attribute__((visibility("default"))) VKAPI_ATTR VkResult VKAPI_CALL
vkNegotiateLoaderLayerInterfaceVersion(VkNegotiateLayerInterface *pVersionStruct) {
    if (!pVersionStruct || pVersionStruct->sType != LAYER_NEGOTIATE_INTERFACE_STRUCT) {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    if (pVersionStruct->loaderLayerInterfaceVersion > 2) {
        pVersionStruct->loaderLayerInterfaceVersion = 2;
    }
    pVersionStruct->pfnGetInstanceProcAddr = cranvr_vk_layer_GetInstanceProcAddr;
    pVersionStruct->pfnGetDeviceProcAddr = cranvr_vk_layer_GetDeviceProcAddr;
    pVersionStruct->pfnGetPhysicalDeviceProcAddr = NULL;
    return VK_SUCCESS;
}
