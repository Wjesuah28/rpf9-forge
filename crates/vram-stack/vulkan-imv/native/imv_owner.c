#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <inttypes.h>
#include <limits.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>
#include <vulkan/vulkan.h>

#define MIB (UINT64_C(1) << 20)
#define SLAB_BYTES (4 * MIB)
#define BASE_BYTES (16 * MIB)
#define COPY_BYTES MIB
#define FRAME_NS UINT64_C(16666667)
enum { WIDTH = 1920, HEIGHT = 1080, SLABS = 8, WINDOW = 2, UPLOADS = 4,
       LINEAR_PARENTS = 8, MAX_FRAMES = 36000, MAX_ITERS = 256 };
static const VkFormat formats[] = {VK_FORMAT_R8G8B8A8_UNORM, VK_FORMAT_D32_SFLOAT};

typedef struct {
    VkDeviceMemory handle;
    VkDeviceSize bytes;
} Memory;

typedef struct {
    VkBuffer buffer;
    Memory memory;
    void *map;
    uint64_t last_transfer;
} Slab;

typedef struct {
    Memory memory;
    uint64_t id;
    unsigned users;
} Parent;

typedef struct {
    VkImage image;
    VkImageView view;
    VkMemoryRequirements req;
    uint32_t type;
} Target;

typedef struct {
    uint64_t priority, slab, parent, parent_bytes, offset;
} Upload;

typedef struct {
    uint64_t transfer, graphics, wait, count;
    Upload items[UPLOADS];
} Batch;

typedef struct {
    uint64_t transfer, graphics, start;
    bool rendered;
    VkCommandBuffer copy, draw;
    VkBuffer buffers[UPLOADS];
    Parent *parents[UPLOADS];
    VkDeviceSize offsets[UPLOADS];
} Flight;

typedef struct {
    VkInstance instance;
    VkPhysicalDevice physical;
    VkDevice device;
    VkPhysicalDeviceMemoryProperties memory;
    uint32_t graphics_family, transfer_family, linear_type;
    VkMemoryRequirements linear_req;
    VkQueue graphics, transfer;
    VkSemaphore graphics_timeline, transfer_timeline;
    VkCommandPool copy_pool, draw_pool;
    VkRenderPass pass;
    VkFramebuffer framebuffer;
    VkPipelineLayout layout;
    VkPipeline pipeline;
    Target targets[2];
    Memory optimal[2];
    Slab slabs[SLABS];
    Parent linear[LINEAR_PARENTS];
    Flight flights[WINDOW];
    Batch pending[WINDOW];
    unsigned queued;
    uint64_t committed, committed_peak, retained_peak, allocs, frees, qf_transfers;
    uint64_t last_transfer, last_graphics, completed_transfer, completed_graphics, next_frame;
    uint64_t frame_ns[MAX_FRAMES];
    unsigned samples;
    uint32_t shader_iters;
    bool paced, initialized, draining;
    const char *vert, *frag;
} Owner;

static uint64_t now_ns(void) {
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
        perror("clock_gettime");
        exit(EXIT_FAILURE);
    }
    return (uint64_t)now.tv_sec * UINT64_C(1000000000) + (uint64_t)now.tv_nsec;
}

static bool check(VkResult result, const char *action) {
    if (result != VK_SUCCESS) {
        fprintf(stderr, "%s: VkResult %d\n", action, result);
        return false;
    }
    return true;
}
#define VK_OK(call) check((call), #call)

static bool device_extensions(VkPhysicalDevice physical) {
    uint32_t count = 0;
    if (!VK_OK(vkEnumerateDeviceExtensionProperties(physical, NULL, &count, NULL)) || !count)
        return false;
    VkExtensionProperties *extensions = calloc(count, sizeof(*extensions));
    if (!extensions)
        return false;
    bool budget = false, pci = false;
    if (VK_OK(vkEnumerateDeviceExtensionProperties(physical, NULL, &count, extensions))) {
        for (uint32_t i = 0; i < count; ++i) {
            budget |= strcmp(extensions[i].extensionName, VK_EXT_MEMORY_BUDGET_EXTENSION_NAME) == 0;
            pci |= strcmp(extensions[i].extensionName, VK_EXT_PCI_BUS_INFO_EXTENSION_NAME) == 0;
        }
    }
    free(extensions);
    return budget && pci;
}

static bool select_physical(Owner *owner, const uint32_t pci[4]) {
    uint32_t count = 0;
    if (!VK_OK(vkEnumeratePhysicalDevices(owner->instance, &count, NULL)) || !count)
        return false;
    VkPhysicalDevice *devices = calloc(count, sizeof(*devices));
    if (!devices)
        return false;
    if (VK_OK(vkEnumeratePhysicalDevices(owner->instance, &count, devices))) {
        for (uint32_t i = 0; i < count; ++i) {
            if (!device_extensions(devices[i]))
                continue;
            VkPhysicalDevicePCIBusInfoPropertiesEXT bus = {
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PCI_BUS_INFO_PROPERTIES_EXT,
            };
            VkPhysicalDeviceProperties2 props = {
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &bus,
            };
            vkGetPhysicalDeviceProperties2(devices[i], &props);
            if (bus.pciDomain == pci[0] && bus.pciBus == pci[1] && bus.pciDevice == pci[2] &&
                bus.pciFunction == pci[3] && props.properties.apiVersion >= VK_API_VERSION_1_3) {
                owner->physical = devices[i];
                break;
            }
        }
    }
    free(devices);
    return owner->physical != VK_NULL_HANDLE;
}

static bool create_context(Owner *owner, const uint32_t pci[4]) {
    const VkApplicationInfo app = {
        .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO, .pApplicationName = "vulkan-imv",
        .apiVersion = VK_API_VERSION_1_3,
    };
    const VkInstanceCreateInfo instance = {
        .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO, .pApplicationInfo = &app,
    };
    if (!VK_OK(vkCreateInstance(&instance, NULL, &owner->instance)) || !select_physical(owner, pci))
        return false;
    VkPhysicalDeviceVulkan13Features sync = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES,
    };
    VkPhysicalDeviceVulkan12Features timeline = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES, .pNext = &sync,
    };
    VkPhysicalDeviceFeatures2 features = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &timeline,
    };
    vkGetPhysicalDeviceFeatures2(owner->physical, &features);
    if (!sync.synchronization2 || !timeline.timelineSemaphore)
        return false;
    timeline = (VkPhysicalDeviceVulkan12Features){
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES, .pNext = &sync,
        .timelineSemaphore = VK_TRUE,
    };
    sync = (VkPhysicalDeviceVulkan13Features){
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_3_FEATURES, .synchronization2 = VK_TRUE,
    };
    uint32_t count = 0;
    vkGetPhysicalDeviceQueueFamilyProperties(owner->physical, &count, NULL);
    VkQueueFamilyProperties *families = calloc(count, sizeof(*families));
    if (!families)
        return false;
    vkGetPhysicalDeviceQueueFamilyProperties(owner->physical, &count, families);
    uint32_t graphics = UINT32_MAX, transfer = UINT32_MAX;
    for (uint32_t i = 0; i < count; ++i) {
        if (!families[i].queueCount)
            continue;
        VkQueueFlags flags = families[i].queueFlags;
        bool video = false;
#ifdef VK_QUEUE_VIDEO_DECODE_BIT_KHR
        if (flags & VK_QUEUE_VIDEO_DECODE_BIT_KHR)
            video = true;
#endif
#ifdef VK_QUEUE_VIDEO_ENCODE_BIT_KHR
        if (flags & VK_QUEUE_VIDEO_ENCODE_BIT_KHR)
            video = true;
#endif
        if ((flags & VK_QUEUE_GRAPHICS_BIT) && graphics == UINT32_MAX)
            graphics = i;
        if (!video && (flags & VK_QUEUE_TRANSFER_BIT) && !(flags & VK_QUEUE_GRAPHICS_BIT) &&
            (transfer == UINT32_MAX || !(flags & VK_QUEUE_COMPUTE_BIT)))
            transfer = i;
    }
    free(families);
    if (graphics == UINT32_MAX)
        return false;
    if (transfer == UINT32_MAX)
        transfer = graphics;
    owner->graphics_family = graphics;
    owner->transfer_family = transfer;
    const float priority = 1.0f;
    const VkDeviceQueueCreateInfo queues[] = {
        {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = graphics,
         .queueCount = 1, .pQueuePriorities = &priority},
        {.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO, .queueFamilyIndex = transfer,
         .queueCount = 1, .pQueuePriorities = &priority},
    };
    const char *extensions[] = {VK_EXT_MEMORY_BUDGET_EXTENSION_NAME};
    const VkDeviceCreateInfo device = {
        .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO, .pNext = &timeline,
        .queueCreateInfoCount = graphics == transfer ? 1 : 2, .pQueueCreateInfos = queues,
        .enabledExtensionCount = 1, .ppEnabledExtensionNames = extensions,
    };
    if (!VK_OK(vkCreateDevice(owner->physical, &device, NULL, &owner->device)))
        return false;
    vkGetDeviceQueue(owner->device, graphics, 0, &owner->graphics);
    vkGetDeviceQueue(owner->device, transfer, 0, &owner->transfer);
    vkGetPhysicalDeviceMemoryProperties(owner->physical, &owner->memory);
    return true;
}

static uint32_t memory_type(const Owner *owner, uint32_t bits, VkMemoryPropertyFlags flags) {
    for (uint32_t i = 0; i < owner->memory.memoryTypeCount; ++i) {
        if ((bits & (UINT32_C(1) << i)) &&
            (owner->memory.memoryTypes[i].propertyFlags & flags) == flags)
            return i;
    }
    return UINT32_MAX;
}

static bool alloc(Owner *owner, Memory *memory, VkDeviceSize bytes, uint32_t type) {
    if (type == UINT32_MAX || memory->handle)
        return false;
    const VkMemoryAllocateInfo info = {
        .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO, .allocationSize = bytes, .memoryTypeIndex = type,
    };
    if (!VK_OK(vkAllocateMemory(owner->device, &info, NULL, &memory->handle)))
        return false;
    memory->bytes = bytes;
    owner->committed += bytes;
    if (owner->committed > owner->committed_peak)
        owner->committed_peak = owner->committed;
    ++owner->allocs;
    return true;
}

static void free_memory(Owner *owner, Memory *memory) {
    if (!memory->handle)
        return;
    vkFreeMemory(owner->device, memory->handle, NULL);
    owner->committed -= memory->bytes;
    ++owner->frees;
    *memory = (Memory){0};
}

static bool create_buffer(const Owner *owner, VkDeviceSize bytes, VkBufferUsageFlags usage,
                          VkBuffer *buffer, VkMemoryRequirements *req) {
    const VkBufferCreateInfo info = {
        .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO, .size = bytes,
        .usage = usage, .sharingMode = VK_SHARING_MODE_EXCLUSIVE,
    };
    if (!VK_OK(vkCreateBuffer(owner->device, &info, NULL, buffer)))
        return false;
    VkMemoryDedicatedRequirements dedicated = {.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_REQUIREMENTS};
    VkMemoryRequirements2 result = {.sType = VK_STRUCTURE_TYPE_MEMORY_REQUIREMENTS_2, .pNext = &dedicated};
    const VkBufferMemoryRequirementsInfo2 query = {
        .sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_REQUIREMENTS_INFO_2, .buffer = *buffer,
    };
    vkGetBufferMemoryRequirements2(owner->device, &query, &result);
    *req = result.memoryRequirements;
    return !dedicated.requiresDedicatedAllocation;
}

static bool prepare_resources(Owner *owner) {
    VkBuffer probe = VK_NULL_HANDLE;
    const bool usable = create_buffer(owner, COPY_BYTES, VK_BUFFER_USAGE_TRANSFER_DST_BIT |
                                      VK_BUFFER_USAGE_VERTEX_BUFFER_BIT, &probe, &owner->linear_req);
    vkDestroyBuffer(owner->device, probe, NULL);
    if (!usable || owner->linear_req.size > SLAB_BYTES)
        return false;
    owner->linear_type = memory_type(owner, owner->linear_req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    if (owner->linear_type == UINT32_MAX)
        return false;

    for (unsigned i = 0; i < 2; ++i) {
        Target *target = &owner->targets[i];
        const VkImageCreateInfo image = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO, .imageType = VK_IMAGE_TYPE_2D,
            .format = formats[i], .extent = {WIDTH, HEIGHT, 1}, .mipLevels = 1, .arrayLayers = 1,
            .samples = VK_SAMPLE_COUNT_1_BIT, .tiling = VK_IMAGE_TILING_OPTIMAL,
            .usage = i == 0 ? VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT : VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT,
            .sharingMode = VK_SHARING_MODE_EXCLUSIVE, .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
        };
        if (!VK_OK(vkCreateImage(owner->device, &image, NULL, &target->image)))
            return false;
        VkMemoryDedicatedRequirements dedicated = {.sType = VK_STRUCTURE_TYPE_MEMORY_DEDICATED_REQUIREMENTS};
        VkMemoryRequirements2 result = {.sType = VK_STRUCTURE_TYPE_MEMORY_REQUIREMENTS_2, .pNext = &dedicated};
        const VkImageMemoryRequirementsInfo2 query = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_REQUIREMENTS_INFO_2, .image = target->image,
        };
        vkGetImageMemoryRequirements2(owner->device, &query, &result);
        if (dedicated.requiresDedicatedAllocation || result.memoryRequirements.size > BASE_BYTES)
            return false;
        target->req = result.memoryRequirements;
    }
    const uint32_t common = memory_type(owner, owner->targets[0].req.memoryTypeBits &
                                       owner->targets[1].req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
    for (unsigned i = 0; i < 2; ++i) {
        Target *target = &owner->targets[i];
        target->type = common != UINT32_MAX ? common : memory_type(owner, target->req.memoryTypeBits,
                                                                  VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (target->type == UINT32_MAX)
            return false;
    }
    return true;
}

static bool init_targets(Owner *owner, const uint64_t place[6]) {
    if (place[0] != 0 || place[3] > 1 || (place[3] == 0 &&
        (place[2] != place[5] || place[5] != owner->targets[1].type ||
         place[4] < owner->targets[0].req.size)))
        return false;
    for (unsigned i = 0; i < 2; ++i) {
        Target *target = &owner->targets[i];
        Memory *pool = &owner->optimal[place[i * 3]];
        const uint64_t offset = place[i * 3 + 1];
        if (place[i * 3 + 2] != target->type || offset % target->req.alignment ||
            offset > BASE_BYTES - target->req.size)
            return false;
        if ((!pool->handle && !alloc(owner, pool, BASE_BYTES, target->type)) ||
            !VK_OK(vkBindImageMemory(owner->device, target->image, pool->handle, offset)))
            return false;
        const VkImageViewCreateInfo view = {
            .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO, .image = target->image,
            .viewType = VK_IMAGE_VIEW_TYPE_2D, .format = formats[i],
            .subresourceRange = {
                .aspectMask = i == 0 ? VK_IMAGE_ASPECT_COLOR_BIT : VK_IMAGE_ASPECT_DEPTH_BIT,
                .levelCount = 1, .layerCount = 1,
            },
        };
        if (!VK_OK(vkCreateImageView(owner->device, &view, NULL, &target->view)))
            return false;
    }
    return true;
}

static bool init_render_pass(Owner *owner) {
    const VkAttachmentDescription attachments[] = {
        {.format = formats[0], .samples = VK_SAMPLE_COUNT_1_BIT, .loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR,
         .storeOp = VK_ATTACHMENT_STORE_OP_STORE, .stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE,
         .stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE, .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
         .finalLayout = VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL},
        {.format = formats[1], .samples = VK_SAMPLE_COUNT_1_BIT, .loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR,
         .storeOp = VK_ATTACHMENT_STORE_OP_DONT_CARE, .stencilLoadOp = VK_ATTACHMENT_LOAD_OP_DONT_CARE,
         .stencilStoreOp = VK_ATTACHMENT_STORE_OP_DONT_CARE, .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
         .finalLayout = VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL},
    };
    const VkAttachmentReference color = {0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL};
    const VkAttachmentReference depth = {1, VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL};
    const VkSubpassDescription subpass = {
        .pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS,
        .colorAttachmentCount = 1, .pColorAttachments = &color, .pDepthStencilAttachment = &depth,
    };
    const VkPipelineStageFlags stages = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT |
        VK_PIPELINE_STAGE_EARLY_FRAGMENT_TESTS_BIT | VK_PIPELINE_STAGE_LATE_FRAGMENT_TESTS_BIT;
    const VkAccessFlags writes = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT |
        VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE_BIT;
    const VkSubpassDependency dependency = {
        .srcSubpass = VK_SUBPASS_EXTERNAL, .dstSubpass = 0, .srcStageMask = stages, .dstStageMask = stages,
        .srcAccessMask = writes, .dstAccessMask = writes | VK_ACCESS_DEPTH_STENCIL_ATTACHMENT_READ_BIT,
    };
    const VkRenderPassCreateInfo pass = {
        .sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO,
        .attachmentCount = 2, .pAttachments = attachments, .subpassCount = 1, .pSubpasses = &subpass,
        .dependencyCount = 1, .pDependencies = &dependency,
    };
    if (!VK_OK(vkCreateRenderPass(owner->device, &pass, NULL, &owner->pass)))
        return false;
    const VkImageView views[] = {owner->targets[0].view, owner->targets[1].view};
    const VkFramebufferCreateInfo fb = {
        .sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO, .renderPass = owner->pass,
        .attachmentCount = 2, .pAttachments = views, .width = WIDTH, .height = HEIGHT, .layers = 1,
    };
    return VK_OK(vkCreateFramebuffer(owner->device, &fb, NULL, &owner->framebuffer));
}

static bool load_shader(const Owner *owner, const char *path, VkShaderModule *module) {
    FILE *file = fopen(path, "rb");
    if (!file) {
        perror(path);
        return false;
    }
    uint32_t code[4096];
    const size_t bytes = fread(code, 1, sizeof(code), file);
    const bool valid = !ferror(file) && feof(file) && bytes >= 20 && bytes % sizeof(code[0]) == 0;
    fclose(file);
    const VkShaderModuleCreateInfo shader = {
        .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO, .codeSize = bytes, .pCode = code,
    };
    return valid && VK_OK(vkCreateShaderModule(owner->device, &shader, NULL, module));
}

static bool init_pipeline(Owner *owner) {
    const VkPushConstantRange range = {
        .stageFlags = VK_SHADER_STAGE_FRAGMENT_BIT, .size = sizeof(owner->shader_iters),
    };
    const VkPipelineLayoutCreateInfo layout = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO, .pushConstantRangeCount = 1,
        .pPushConstantRanges = &range,
    };
    if (!VK_OK(vkCreatePipelineLayout(owner->device, &layout, NULL, &owner->layout)))
        return false;
    VkShaderModule vert = VK_NULL_HANDLE, frag = VK_NULL_HANDLE;
    const bool loaded = load_shader(owner, owner->vert, &vert) && load_shader(owner, owner->frag, &frag);
    const VkPipelineShaderStageCreateInfo shaders[] = {
        {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_VERTEX_BIT,
         .module = vert, .pName = "main"},
        {.sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO, .stage = VK_SHADER_STAGE_FRAGMENT_BIT,
         .module = frag, .pName = "main"},
    };
    const VkVertexInputBindingDescription binding = {.stride = 2 * sizeof(float)};
    const VkVertexInputAttributeDescription attribute = {.format = VK_FORMAT_R32G32_SFLOAT};
    const VkPipelineVertexInputStateCreateInfo vertex = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
        .vertexBindingDescriptionCount = 1, .pVertexBindingDescriptions = &binding,
        .vertexAttributeDescriptionCount = 1, .pVertexAttributeDescriptions = &attribute,
    };
    const VkPipelineInputAssemblyStateCreateInfo input = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
        .topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST,
    };
    const VkViewport viewport = {.width = WIDTH, .height = HEIGHT, .maxDepth = 1.0f};
    const VkRect2D scissor = {.extent = {WIDTH, HEIGHT}};
    const VkPipelineViewportStateCreateInfo view = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
        .viewportCount = 1, .pViewports = &viewport, .scissorCount = 1, .pScissors = &scissor,
    };
    const VkPipelineRasterizationStateCreateInfo raster = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
        .polygonMode = VK_POLYGON_MODE_FILL, .cullMode = VK_CULL_MODE_NONE, .lineWidth = 1.0f,
    };
    const VkPipelineMultisampleStateCreateInfo samples = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO, .rasterizationSamples = VK_SAMPLE_COUNT_1_BIT,
    };
    const VkPipelineDepthStencilStateCreateInfo depth = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO,
        .depthTestEnable = VK_TRUE, .depthWriteEnable = VK_TRUE, .depthCompareOp = VK_COMPARE_OP_LESS_OR_EQUAL,
    };
    const VkPipelineColorBlendAttachmentState mask = {
        .colorWriteMask = VK_COLOR_COMPONENT_R_BIT | VK_COLOR_COMPONENT_G_BIT |
                          VK_COLOR_COMPONENT_B_BIT | VK_COLOR_COMPONENT_A_BIT,
    };
    const VkPipelineColorBlendStateCreateInfo blend = {
        .sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
        .attachmentCount = 1, .pAttachments = &mask,
    };
    const VkGraphicsPipelineCreateInfo pipeline = {
        .sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO, .stageCount = 2, .pStages = shaders,
        .pVertexInputState = &vertex, .pInputAssemblyState = &input, .pViewportState = &view,
        .pRasterizationState = &raster, .pMultisampleState = &samples, .pDepthStencilState = &depth,
        .pColorBlendState = &blend, .layout = owner->layout, .renderPass = owner->pass,
    };
    const bool ok = loaded && VK_OK(vkCreateGraphicsPipelines(owner->device, VK_NULL_HANDLE, 1,
                                                             &pipeline, NULL, &owner->pipeline));
    vkDestroyShaderModule(owner->device, frag, NULL);
    vkDestroyShaderModule(owner->device, vert, NULL);
    return ok;
}

static bool init_slabs(Owner *owner) {
    for (unsigned i = 0; i < SLABS; ++i) {
        Slab *slab = &owner->slabs[i];
        VkMemoryRequirements req;
        if (!create_buffer(owner, SLAB_BYTES, VK_BUFFER_USAGE_TRANSFER_SRC_BIT, &slab->buffer, &req) ||
            req.size != SLAB_BYTES)
            return false;
        const uint32_t type = memory_type(owner, req.memoryTypeBits,
            VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        if (!alloc(owner, &slab->memory, SLAB_BYTES, type) ||
            !VK_OK(vkBindBufferMemory(owner->device, slab->buffer, slab->memory.handle, 0)) ||
            !VK_OK(vkMapMemory(owner->device, slab->memory.handle, 0, SLAB_BYTES, 0, &slab->map)))
            return false;
        memset(slab->map, 0, SLAB_BYTES);
    }
    return true;
}

static bool init_queues(Owner *owner) {
    const VkSemaphoreTypeCreateInfo type = {
        .sType = VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO, .semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE,
    };
    const VkSemaphoreCreateInfo sem = {.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO, .pNext = &type};
    VkCommandPoolCreateInfo pool = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO, .flags = VK_COMMAND_POOL_CREATE_RESET_COMMAND_BUFFER_BIT,
        .queueFamilyIndex = owner->transfer_family,
    };
    if (!VK_OK(vkCreateSemaphore(owner->device, &sem, NULL, &owner->transfer_timeline)) ||
        !VK_OK(vkCreateSemaphore(owner->device, &sem, NULL, &owner->graphics_timeline)) ||
        !VK_OK(vkCreateCommandPool(owner->device, &pool, NULL, &owner->copy_pool)))
        return false;
    pool.queueFamilyIndex = owner->graphics_family;
    if (!VK_OK(vkCreateCommandPool(owner->device, &pool, NULL, &owner->draw_pool)))
        return false;
    VkCommandBufferAllocateInfo info = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO, .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
        .commandBufferCount = 1,
    };
    for (unsigned i = 0; i < WINDOW; ++i) {
        info.commandPool = owner->copy_pool;
        if (!VK_OK(vkAllocateCommandBuffers(owner->device, &info, &owner->flights[i].copy)))
            return false;
        info.commandPool = owner->draw_pool;
        if (!VK_OK(vkAllocateCommandBuffers(owner->device, &info, &owner->flights[i].draw)))
            return false;
    }
    return true;
}

static Parent *find_parent(Owner *owner, uint64_t id) {
    for (unsigned i = 0; i < LINEAR_PARENTS; ++i) {
        if (owner->linear[i].id == id)
            return &owner->linear[i];
    }
    return NULL;
}

static bool prepare_upload(Owner *owner, Flight *flight, const Batch *batch, unsigned i) {
    const Upload *upload = &batch->items[i];
    if (upload->slab >= SLABS || upload->parent == 0 || upload->priority > 2 ||
        upload->parent_bytes != (upload->priority == 2 ? SLAB_BYTES : BASE_BYTES) ||
        upload->offset % owner->linear_req.alignment ||
        upload->offset > upload->parent_bytes - owner->linear_req.size)
        return false;
    Slab *slab = &owner->slabs[upload->slab];
    if (slab->last_transfer > owner->completed_transfer)
        return false;

    Parent *parent = find_parent(owner, upload->parent);
    if (!parent) {
        parent = find_parent(owner, 0);
        if (!parent || !alloc(owner, &parent->memory, upload->parent_bytes, owner->linear_type))
            return false;
        parent->id = upload->parent;
    }
    if (parent->memory.bytes != upload->parent_bytes)
        return false;
    for (unsigned f = 0; f < WINDOW; ++f) {
        for (unsigned u = 0; u < UPLOADS; ++u) {
            const Flight *other = &owner->flights[f];
            if (other->parents[u] == parent && upload->offset < other->offsets[u] + owner->linear_req.size &&
                other->offsets[u] < upload->offset + owner->linear_req.size)
                return false;
        }
    }
    VkMemoryRequirements req;
    if (!create_buffer(owner, COPY_BYTES, VK_BUFFER_USAGE_TRANSFER_DST_BIT | VK_BUFFER_USAGE_VERTEX_BUFFER_BIT,
                       &flight->buffers[i], &req) ||
        req.size != owner->linear_req.size || req.alignment != owner->linear_req.alignment ||
        !(req.memoryTypeBits & (UINT32_C(1) << owner->linear_type)) ||
        !VK_OK(vkBindBufferMemory(owner->device, flight->buffers[i], parent->memory.handle, upload->offset)))
        return false;
    ++parent->users;
    flight->parents[i] = parent;
    flight->offsets[i] = upload->offset;
    const float triangle[] = {-1.0f, -1.0f, 3.0f, -1.0f, -1.0f, 3.0f};
    memcpy(slab->map, triangle, sizeof(triangle));
    slab->last_transfer = batch->transfer;
    return true;
}

static void destroy_uploads(Owner *owner, Flight *flight) {
    for (unsigned i = 0; i < UPLOADS; ++i) {
        vkDestroyBuffer(owner->device, flight->buffers[i], NULL);
        flight->buffers[i] = VK_NULL_HANDLE;
        if (flight->parents[i]) {
            --flight->parents[i]->users;
            flight->parents[i] = NULL;
        }
    }
    flight->transfer = 0;
    flight->graphics = 0;
}

static bool begin_commands(VkCommandBuffer cmd) {
    const VkCommandBufferBeginInfo begin = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO, .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
    };
    return VK_OK(vkResetCommandBuffer(cmd, 0)) && VK_OK(vkBeginCommandBuffer(cmd, &begin));
}

static void ownership_barriers(const Owner *owner, const Flight *flight, uint32_t count,
                               VkCommandBuffer cmd, bool acquire) {
    VkBufferMemoryBarrier2 barriers[UPLOADS];
    for (uint32_t i = 0; i < count; ++i) {
        barriers[i] = (VkBufferMemoryBarrier2){
            .sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER_2,
            .srcStageMask = acquire ? VK_PIPELINE_STAGE_2_NONE : VK_PIPELINE_STAGE_2_COPY_BIT,
            .srcAccessMask = acquire ? VK_ACCESS_2_NONE : VK_ACCESS_2_TRANSFER_WRITE_BIT,
            .dstStageMask = acquire ? VK_PIPELINE_STAGE_2_VERTEX_ATTRIBUTE_INPUT_BIT : VK_PIPELINE_STAGE_2_NONE,
            .dstAccessMask = acquire ? VK_ACCESS_2_VERTEX_ATTRIBUTE_READ_BIT : VK_ACCESS_2_NONE,
            .srcQueueFamilyIndex = owner->transfer_family, .dstQueueFamilyIndex = owner->graphics_family,
            .buffer = flight->buffers[i], .size = COPY_BYTES,
        };
    }
    const VkDependencyInfo info = {
        .sType = VK_STRUCTURE_TYPE_DEPENDENCY_INFO, .bufferMemoryBarrierCount = count,
        .pBufferMemoryBarriers = barriers,
    };
    vkCmdPipelineBarrier2(cmd, &info);
}

static bool record_frame(const Owner *owner, const Flight *flight, const Batch *batch) {
    if (!begin_commands(flight->copy))
        return false;
    for (unsigned i = 0; i < batch->count; ++i) {
        const VkBufferCopy region = {.size = COPY_BYTES};
        vkCmdCopyBuffer(flight->copy, owner->slabs[batch->items[i].slab].buffer, flight->buffers[i], 1, &region);
    }
    if (batch->wait)
        ownership_barriers(owner, flight, (uint32_t)batch->count, flight->copy, false);
    if (!VK_OK(vkEndCommandBuffer(flight->copy)) || !begin_commands(flight->draw))
        return false;
    if (batch->wait)
        ownership_barriers(owner, flight, (uint32_t)batch->count, flight->draw, true);
    const VkClearValue clear[] = {{.color = {.float32 = {0.0f, 0.0f, 0.0f, 1.0f}}},
                                  {.depthStencil = {.depth = 1.0f}}};
    const VkRenderPassBeginInfo pass = {
        .sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO, .renderPass = owner->pass,
        .framebuffer = owner->framebuffer, .renderArea = {.extent = {WIDTH, HEIGHT}},
        .clearValueCount = 2, .pClearValues = clear,
    };
    vkCmdBeginRenderPass(flight->draw, &pass, VK_SUBPASS_CONTENTS_INLINE);
    vkCmdBindPipeline(flight->draw, VK_PIPELINE_BIND_POINT_GRAPHICS, owner->pipeline);
    vkCmdPushConstants(flight->draw, owner->layout, VK_SHADER_STAGE_FRAGMENT_BIT, 0,
                       sizeof(owner->shader_iters), &owner->shader_iters);
    const VkDeviceSize offset = 0;
    for (unsigned i = 0; i < batch->count; ++i) {
        vkCmdBindVertexBuffers(flight->draw, 0, 1, &flight->buffers[i], &offset);
        vkCmdDraw(flight->draw, 3, 1, 0, 0);
    }
    vkCmdEndRenderPass(flight->draw);
    return VK_OK(vkEndCommandBuffer(flight->draw));
}

static VkSemaphoreSubmitInfo timeline_point(VkSemaphore sem, uint64_t value) {
    return (VkSemaphoreSubmitInfo){
        .sType = VK_STRUCTURE_TYPE_SEMAPHORE_SUBMIT_INFO, .semaphore = sem, .value = value,
        .stageMask = VK_PIPELINE_STAGE_2_ALL_COMMANDS_BIT,
    };
}

static bool submit(VkQueue queue, VkCommandBuffer cmd, const VkSemaphoreSubmitInfo *wait,
                   const VkSemaphoreSubmitInfo *signal) {
    const VkCommandBufferSubmitInfo commands = {
        .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_SUBMIT_INFO, .commandBuffer = cmd,
    };
    const VkSubmitInfo2 info = {
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO_2, .waitSemaphoreInfoCount = wait ? 1 : 0,
        .pWaitSemaphoreInfos = wait, .commandBufferInfoCount = cmd ? 1 : 0,
        .pCommandBufferInfos = cmd ? &commands : NULL,
        .signalSemaphoreInfoCount = 1, .pSignalSemaphoreInfos = signal,
    };
    return VK_OK(vkQueueSubmit2(queue, 1, &info, VK_NULL_HANDLE));
}

static bool submit_frame_batch(Owner *owner, Flight *flight, const Batch *batch) {
    flight->start = now_ns();
    flight->transfer = batch->transfer;
    flight->graphics = batch->graphics;
    flight->rendered = !owner->draining;
    if (flight->rendered) {
        for (unsigned i = 0; i < batch->count; ++i) {
            if (!prepare_upload(owner, flight, batch, i))
                return false;
        }
        if (!record_frame(owner, flight, batch))
            return false;
    }
    /* On a safety stop, undispatched frames only advance the timelines in
       queue order. They perform no uploads, allocations, or draws. */
    const VkSemaphoreSubmitInfo transfer = timeline_point(owner->transfer_timeline, batch->transfer);
    const VkSemaphoreSubmitInfo graphics = timeline_point(owner->graphics_timeline, batch->graphics);
    if (!submit(owner->transfer, flight->rendered ? flight->copy : VK_NULL_HANDLE, NULL, &transfer) ||
        !submit(owner->graphics, flight->rendered ? flight->draw : VK_NULL_HANDLE, &transfer, &graphics))
        return false;
    if (flight->rendered && batch->wait)
        owner->qf_transfers += batch->count;
    owner->last_transfer = batch->transfer;
    owner->last_graphics = batch->graphics;
    owner->next_frame = flight->start + FRAME_NS;
    return true;
}

static bool progress(Owner *owner) {
    uint64_t transfer, graphics;
    if (!VK_OK(vkGetSemaphoreCounterValue(owner->device, owner->transfer_timeline, &transfer)) ||
        !VK_OK(vkGetSemaphoreCounterValue(owner->device, owner->graphics_timeline, &graphics)))
        return false;
    if (transfer == owner->completed_transfer && graphics == owner->completed_graphics)
        return true;
    owner->completed_transfer = transfer;
    owner->completed_graphics = graphics;
    uint64_t done = now_ns();
    for (unsigned i = 0; i < WINDOW; ++i) {
        Flight *flight = &owner->flights[i];
        if (flight->graphics && transfer >= flight->transfer && graphics >= flight->graphics) {
            if (flight->rendered) {
                if (owner->samples >= MAX_FRAMES)
                    return false;
                owner->frame_ns[owner->samples++] = done - flight->start;
            }
            destroy_uploads(owner, flight);
        }
    }
    uint64_t retained = 0;
    for (unsigned i = 0; i < LINEAR_PARENTS; ++i) {
        if (!owner->linear[i].users)
            retained += owner->linear[i].memory.bytes;
    }
    if (retained > owner->retained_peak)
        owner->retained_peak = retained;
    return printf("COMPLETE %" PRIu64 " %" PRIu64 "\n", transfer, graphics) >= 0;
}

static bool query_budget(const Owner *owner, uint64_t id) {
    VkPhysicalDeviceMemoryBudgetPropertiesEXT budget = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_BUDGET_PROPERTIES_EXT,
    };
    VkPhysicalDeviceMemoryProperties2 properties = {
        .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MEMORY_PROPERTIES_2, .pNext = &budget,
    };
    const uint64_t captured = now_ns();
    vkGetPhysicalDeviceMemoryProperties2(owner->physical, &properties);
    uint32_t heap = owner->memory.memoryTypes[owner->linear_type].heapIndex;
    return printf("BUDGET %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64 "\n",
                  id, budget.heapBudget[heap], budget.heapUsage[heap], captured) >= 0;
}

static bool fields(char **cursor, uint64_t values[], size_t count) {
    for (size_t i = 0; i < count; ++i) {
        const char *word = strtok_r(NULL, " \n", cursor);
        char *end;
        if (!word || *word < '0' || *word > '9')
            return false;
        errno = 0;
        const uintmax_t value = strtoumax(word, &end, 10);
        if (errno || *end || value > UINT64_MAX)
            return false;
        values[i] = (uint64_t)value;
    }
    return true;
}

static bool queue_batch(Owner *owner, char **cursor) {
    uint64_t head[6];
    if (!owner->initialized || owner->draining || owner->queued == WINDOW || !fields(cursor, head, 6) ||
        head[5] == 0 || head[5] > UPLOADS ||
        head[0] != owner->last_transfer + owner->queued + 1 ||
        head[1] != owner->last_graphics + owner->queued + 1 || head[1] > MAX_FRAMES)
        return false;
    const bool qfot = owner->transfer_family != owner->graphics_family;
    if (qfot ? (head[2] != owner->transfer_family || head[3] != owner->graphics_family || head[4] != head[0])
             : (head[2] || head[3] || head[4]))
        return false;
    Batch batch = {.transfer = head[0], .graphics = head[1], .wait = head[4], .count = head[5]};
    for (unsigned i = 0; i < batch.count; ++i) {
        uint64_t item[5];
        if (!fields(cursor, item, 5) || (i && item[0] < batch.items[i - 1].priority))
            return false;
        batch.items[i] = (Upload){item[0], item[1], item[2], item[3], item[4]};
    }
    if (strtok_r(NULL, " \n", cursor))
        return false;
    owner->pending[owner->queued++] = batch;
    return true;
}

static bool control(Owner *owner, char *line, bool *stop) {
    char *cursor;
    const char *verb = strtok_r(line, " \n", &cursor);
    if (!verb)
        return false;
    if (strcmp(verb, "SUBMIT_FRAME_BATCH") == 0)
        return queue_batch(owner, &cursor);
    if (strcmp(verb, "DRAIN") == 0 && !strtok_r(NULL, " \n", &cursor)) {
        owner->draining = true;
        return true;
    }
    if (strcmp(verb, "QUERY_VK_BUDGET") == 0) {
        uint64_t id;
        return fields(&cursor, &id, 1) && !strtok_r(NULL, " \n", &cursor) && query_budget(owner, id);
    }
    if (strcmp(verb, "INIT") == 0) {
        uint64_t place[6];
        if (owner->initialized || !fields(&cursor, place, 6) || strtok_r(NULL, " \n", &cursor) ||
            !init_targets(owner, place) || !init_slabs(owner) || !init_render_pass(owner) ||
            !init_pipeline(owner) || !init_queues(owner))
            return false;
        owner->initialized = true;
        return puts("INITIALIZED") >= 0;
    }
    if (strcmp(verb, "RELEASE_PARENT") == 0) {
        uint64_t id;
        if (!fields(&cursor, &id, 1) || !id || strtok_r(NULL, " \n", &cursor))
            return false;
        Parent *parent = find_parent(owner, id);
        if (!parent)
            return owner->draining; /* Parents of dropped frames were never allocated. */
        if (parent->users)
            return false;
        free_memory(owner, &parent->memory);
        parent->id = 0;
        return true;
    }
    if (strcmp(verb, "SHUTDOWN") == 0 && !strtok_r(NULL, " \n", &cursor) && !owner->queued &&
        owner->last_transfer == owner->completed_transfer && owner->last_graphics == owner->completed_graphics) {
        *stop = true;
        return true;
    }
    return false;
}

static bool loop(Owner *owner) {
    const Target *color = &owner->targets[0], *depth = &owner->targets[1];
    if (printf("READY %u %u %" PRIu64 " %" PRIu64 " %" PRIu64 " %" PRIu64 " %u %" PRIu64 " %" PRIu64 " %u\n",
               owner->transfer_family, owner->graphics_family, owner->linear_req.size,
               owner->linear_req.alignment, color->req.size, color->req.alignment, color->type,
               depth->req.size, depth->req.alignment, depth->type) < 0)
        return false;
    bool stop = false;
    while (!stop) {
        if (owner->initialized && (owner->last_transfer != owner->completed_transfer ||
            owner->last_graphics != owner->completed_graphics) && !progress(owner))
            return false;
        int timeout = -1;
        for (unsigned i = 0; i < WINDOW; ++i) {
            if (owner->flights[i].graphics) {
                timeout = 2;
                continue;
            }
            if (!owner->queued)
                continue;
            uint64_t now = now_ns();
            if (owner->paced && !owner->draining && now < owner->next_frame) {
                int delay = (int)((owner->next_frame - now + UINT64_C(999999)) / UINT64_C(1000000));
                if (timeout < 0 || delay < timeout)
                    timeout = delay;
                continue;
            }
            if (!submit_frame_batch(owner, &owner->flights[i], &owner->pending[0]))
                return false;
            --owner->queued;
            if (owner->queued)
                owner->pending[0] = owner->pending[1];
            timeout = 2;
        }
        struct pollfd input = {.fd = STDIN_FILENO, .events = POLLIN};
        const int ready = poll(&input, 1, timeout);
        if (ready < 0 && errno == EINTR)
            continue;
        if (ready < 0)
            return false;
        if (ready > 0) {
            char line[512];
            if (!fgets(line, sizeof(line), stdin) || !strchr(line, '\n') || !control(owner, line, &stop)) {
                fprintf(stderr, "IPC Vulkan inválido, interrumpido o fallido\n");
                return false;
            }
        }
    }
    return true;
}

static bool close_owner(Owner *owner) {
    bool ok = true;
    if (owner->device) {
        ok = VK_OK(vkDeviceWaitIdle(owner->device));
        vkDestroyCommandPool(owner->device, owner->copy_pool, NULL);
        vkDestroyCommandPool(owner->device, owner->draw_pool, NULL);
        for (unsigned i = 0; i < WINDOW; ++i)
            destroy_uploads(owner, &owner->flights[i]);
        for (unsigned i = 0; i < LINEAR_PARENTS; ++i)
            free_memory(owner, &owner->linear[i].memory);
        vkDestroySemaphore(owner->device, owner->transfer_timeline, NULL);
        vkDestroySemaphore(owner->device, owner->graphics_timeline, NULL);
        vkDestroyPipeline(owner->device, owner->pipeline, NULL);
        vkDestroyPipelineLayout(owner->device, owner->layout, NULL);
        vkDestroyFramebuffer(owner->device, owner->framebuffer, NULL);
        vkDestroyRenderPass(owner->device, owner->pass, NULL);
        for (unsigned i = 0; i < 2; ++i) {
            vkDestroyImageView(owner->device, owner->targets[i].view, NULL);
            vkDestroyImage(owner->device, owner->targets[i].image, NULL);
        }
        for (unsigned i = 0; i < 2; ++i)
            free_memory(owner, &owner->optimal[i]);
        for (unsigned i = 0; i < SLABS; ++i) {
            Slab *slab = &owner->slabs[i];
            if (slab->map)
                vkUnmapMemory(owner->device, slab->memory.handle);
            vkDestroyBuffer(owner->device, slab->buffer, NULL);
            free_memory(owner, &slab->memory);
        }
        vkDestroyDevice(owner->device, NULL);
    }
    vkDestroyInstance(owner->instance, NULL);
    return ok;
}

static int compare(const void *left, const void *right) {
    const uint64_t a = *(const uint64_t *)left, b = *(const uint64_t *)right;
    return (a > b) - (a < b);
}

static void percentile(const Owner *owner, unsigned thousandths) {
    if (!owner->samples) {
        fputs("null", stdout);
        return;
    }
    size_t rank = ((size_t)owner->samples * thousandths + 999) / 1000;
    printf("%.3f", (double)owner->frame_ns[rank - 1] / 1000000.0);
}

static void report(Owner *owner) {
    qsort(owner->frame_ns, owner->samples, sizeof(owner->frame_ns[0]), compare);
    fputs("REPORT {\"frame_ms\":{\"P50\":", stdout);
    percentile(owner, 500);
    fputs(",\"P95\":", stdout);
    percentile(owner, 950);
    fputs(",\"P99\":", stdout);
    percentile(owner, 990);
    fputs(",\"P99.9\":", stdout);
    percentile(owner, 999);
    printf("},\"frames\":%u,\"mode\":\"%s\",\"committed_peak_bytes\":%" PRIu64
           ",\"retained_peak_bytes\":%" PRIu64 ",\"vk_allocs\":%" PRIu64 ",\"vk_frees\":%" PRIu64
           ",\"qf_transfers\":%" PRIu64 "}\n", owner->samples,
           owner->paced ? "paced-60fps" : "unpaced", owner->committed_peak,
           owner->retained_peak, owner->allocs, owner->frees, owner->qf_transfers);
}

int main(int argc, char **argv) {
    char extra, *end;
    uint32_t pci[4];
    if (argc != 6 || (strcmp(argv[1], "--paced-60fps") && strcmp(argv[1], "--unpaced")) ||
        sscanf(argv[2], "%" SCNx32 ":%" SCNx32 ":%" SCNx32 ".%" SCNx32 "%c",
               &pci[0], &pci[1], &pci[2], &pci[3], &extra) != 4) {
        fprintf(stderr, "uso: imv_owner --paced-60fps|--unpaced PCI shader_iters scene.vert.spv scene.frag.spv\n");
        return EXIT_FAILURE;
    }
    errno = 0;
    const unsigned long iters = strtoul(argv[3], &end, 10);
    if (errno || end == argv[3] || *end || iters > MAX_ITERS)
        return EXIT_FAILURE;
    setvbuf(stdin, NULL, _IONBF, 0);
    setvbuf(stdout, NULL, _IOLBF, 0);
    Owner owner = {.paced = strcmp(argv[1], "--paced-60fps") == 0, .shader_iters = (uint32_t)iters,
                   .vert = argv[4], .frag = argv[5]};
    bool ok = create_context(&owner, pci) && prepare_resources(&owner);
    if (!ok)
        fprintf(stderr, "No se pudo preparar Vulkan 1.3 con presupuesto y PCI para %s\n", argv[2]);
    else
        ok = loop(&owner);
    const bool closed = close_owner(&owner);
    report(&owner);
    return ok && closed ? EXIT_SUCCESS : EXIT_FAILURE;
}
