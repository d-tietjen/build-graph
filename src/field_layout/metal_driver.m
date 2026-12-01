#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <AvailabilityMacros.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include "metal_bindings.h"

typedef struct { float x, y; } CosmosPoint;
typedef struct { uint32_t target; float bias, strength, rest; } Link;
typedef struct { float gravity, repulsion, spring; } Forces;
typedef struct { uint32_t nodes, groups, table_mask, cooperative_masses; } Config;
typedef struct { float gravity, repulsion, spring; uint32_t epoch, tile_epoch; } Step;
typedef struct { uint32_t shift, first_grid, epoch; } SortPass;

enum {
    GroupSize = CosmosThreadsPerGroup, RadixBits = 4, RadixDigits = 1 << RadixBits, TickBatch = 24,
    FirstLevel = 2, LastLevel = 13, LevelCount = LastLevel - FirstLevel + 1,
    CooperativeCells = 8 * 8, TileEpochTicks = 10 * TickBatch,
    DenseMassCells = 8 * 8 + 16 * 16 + 32 * 32, DenseMassWidth = 32,
    DenseMassDefaultNodes = 32768,
    SpringGatherDefaultNodes = 32768,
    SplitRepulsionDefaultNodes = 32768,
    SpringOrderWindow = 4096, SpringDegreeBins = 38,
    FirstFineTileSide = (1 << 10) / 8, LastFineTileSide = (1 << LastLevel) / 8,
    FineTileWords = 4 * LastFineTileSide * LastFineTileSide - FirstFineTileSide * FirstFineTileSide
};
_Static_assert(GroupSize <= UINT8_MAX + 1, "Local radix ranks must fit in one byte");
typedef NS_ENUM(NSUInteger, Kernel) {
    Gravity, Records, Histogram, Prefix, Scatter, Masses, CoarseMasses, DenseMasses,
    Repulsion, CombineRepulsion, GatherSpringTargets, Springs, KernelCount
};
typedef NS_ENUM(NSUInteger, ProfileStage) {
    StageGravity, StageRecords, StageRadix, StageMasses, StageRepulsion, StageSprings, StageCount
};

static int failure(char *dst, size_t size, NSString *message) {
    if (size) snprintf(dst, size, "%s", message.UTF8String ?: "Metal error");
    return 1;
}

static void mark_phase(uint64_t *last, const char *name) {
    if (!last) return;
    uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    fprintf(stderr, "metal %s %.3f ms\n", name, (double)(now - *last) / 1e6);
    *last = now;
}

static void dispatch_sized(id<MTLComputeCommandEncoder> command, NSUInteger groups,
                           NSUInteger grids, NSUInteger threads) {
    [command dispatchThreadgroups:MTLSizeMake(groups, grids, 1)
            threadsPerThreadgroup:MTLSizeMake(threads, 1, 1)];
    [command memoryBarrierWithScope:MTLBarrierScopeBuffers];
}

static void dispatch(id<MTLComputeCommandEncoder> command, NSUInteger groups, NSUInteger grids) {
    dispatch_sized(command, groups, grids, GroupSize);
}

static uint32_t spring_degree_bin(uint32_t degree) {
    // Exact bins through eight links, then bins with power-of-two limits.
    return degree <= 8 ? degree : 5u + 32u - (uint32_t)__builtin_clz(degree - 1);
}

static id<MTLBuffer> make_spring_order(id<MTLDevice> device, const uint32_t *offsets, uint32_t nodes) {
    id<MTLBuffer> buffer = [device newBufferWithLength:2 * (NSUInteger)nodes * sizeof(uint32_t)
                                               options:MTLResourceStorageModeShared];
    if (!buffer) return nil;
    for (uint32_t pass = 0; pass < 2; ++pass) {
        const uint32_t *rows = offsets + pass * (nodes + 1);
        uint32_t *order = (uint32_t *)buffer.contents + pass * nodes;
        // Group similar length rows while keeping each region of node IDs
        // together and preserving each row's original traversal order.
        for (uint32_t start = 0; start < nodes; start += SpringOrderWindow) {
            uint32_t end = MIN(start + SpringOrderWindow, nodes);
            uint32_t cursors[SpringDegreeBins] = {0};
            for (uint32_t i = start; i < end; ++i)
                ++cursors[spring_degree_bin(rows[i + 1] - rows[i])];
            uint32_t position = start;
            for (uint32_t bin = 0; bin < SpringDegreeBins; ++bin) {
                uint32_t count = cursors[bin];
                cursors[bin] = position;
                position += count;
            }
            for (uint32_t i = start; i < end; ++i)
                order[cursors[spring_degree_bin(rows[i + 1] - rows[i])]++] = i;
        }
    }
    return buffer;
}

static id<MTLCounterSampleBuffer> make_stage_samples(id<MTLDevice> device, NSUInteger count) {
    if (@available(macOS 11.0, *)) {
        if ([device supportsCounterSampling:MTLCounterSamplingPointAtStageBoundary]) {
            for (id<MTLCounterSet> set in device.counterSets) {
                if (![set.name isEqualToString:MTLCommonCounterSetTimestamp]) continue;
                MTLCounterSampleBufferDescriptor *descriptor = [MTLCounterSampleBufferDescriptor new];
                descriptor.counterSet = set;
                descriptor.storageMode = MTLStorageModeShared;
                descriptor.sampleCount = count;
                descriptor.label = @"Cosmos stage timestamps";
                NSError *detail = nil;
                id<MTLCounterSampleBuffer> buffer = [device newCounterSampleBufferWithDescriptor:descriptor error:&detail];
                if (!buffer) fprintf(stderr, "metal stage_profile unavailable (%s)\n",
                                     detail.localizedDescription.UTF8String ?: "counter allocation failed");
                return buffer;
            }
        }
    }
    fprintf(stderr, "metal stage_profile unavailable (stage timestamp counters are unavailable)\n");
    return nil;
}

static id<MTLComputeCommandEncoder> stage_encoder(id<MTLCommandBuffer> commands,
                                                  id<MTLCounterSampleBuffer> samples, NSUInteger index) {
    if (@available(macOS 11.0, *)) {
        if (samples) {
            MTLComputePassDescriptor *pass = [MTLComputePassDescriptor computePassDescriptor];
            pass.dispatchType = MTLDispatchTypeSerial;
            MTLComputePassSampleBufferAttachmentDescriptor *attachment = pass.sampleBufferAttachments[0];
            attachment.sampleBuffer = samples;
            attachment.startOfEncoderSampleIndex = index;
            attachment.endOfEncoderSampleIndex = index + 1;
            return [commands computeCommandEncoderWithDescriptor:pass];
        }
    }
    return [commands computeCommandEncoder];
}

static void report_stages(id<MTLDevice> device, id<MTLCounterSampleBuffer> samples,
                          MTLTimestamp cpu_start, MTLTimestamp gpu_start,
                          NSUInteger stages, NSUInteger batches, size_t ticks) {
    static const char *labels[] = {"gravity", "records", "radix_sort", "mass_grid", "repulsion", "springs"};
    MTLTimestamp cpu_end = 0, gpu_end = 0;
    [device sampleTimestamps:&cpu_end gpuTimestamp:&gpu_end];
    NSUInteger count = 2 * stages * batches;
    NSData *data = [samples resolveCounterRange:NSMakeRange(0, count)];
    if (cpu_end <= cpu_start || gpu_end <= gpu_start || data.length != count * sizeof(MTLCounterResultTimestamp)) {
        fprintf(stderr, "metal stage_profile unavailable (counter calibration or resolution failed)\n");
        return;
    }
    double ms_per_counter_unit = (double)(cpu_end - cpu_start) / (double)(gpu_end - gpu_start) / 1e6;
    const MTLCounterResultTimestamp *values = data.bytes;
    for (NSUInteger stage = 0; stage < stages; ++stage) {
        double total = 0;
        NSUInteger valid = 0;
        for (NSUInteger batch = 0; batch < batches; ++batch) {
            NSUInteger index = 2 * (batch * stages + stage);
            uint64_t start = values[index].timestamp, end = values[index + 1].timestamp;
            if (!start || end < start || end == MTLCounterErrorValue) continue;
            total += (double)(end - start) * ms_per_counter_unit;
            ++valid;
        }
        if (valid) {
            double mean = total / valid;
            fprintf(stderr, "metal stage %s %.4f ms/tick, estimate %.1f ms over %zu ticks (%lu/%lu samples)\n",
                    labels[stage], mean, mean * ticks, ticks, (unsigned long)valid, (unsigned long)batches);
        } else {
            fprintf(stderr, "metal stage %s unavailable (no valid samples)\n", labels[stage]);
        }
    }
}

int cosmos_metal_layout(
    const unsigned char *shader, size_t shader_len,
    CosmosPoint *points, uint32_t nodes, const uint32_t *order, const CosmosPoint *jitter,
    const uint32_t *offsets, const Link *links, uint32_t link_count,
    const Forces *forces, size_t tick_count, int profile, char *error, size_t error_size
) {
    @autoreleasepool {
        uint64_t phase_start = profile ? clock_gettime_nsec_np(CLOCK_UPTIME_RAW) : 0;
        uint64_t *phase = profile ? &phase_start : NULL;
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        mark_phase(phase, "device_setup");
        if (!device) return failure(error, error_size, @"No Metal compute device is available in this session");

        const char *mass_sum = getenv("BUILD_GRAPH_METAL_PARALLEL_MASS_SUM");
        const char *gather = getenv("BUILD_GRAPH_METAL_COOPERATIVE_MASSES");
        const BOOL request_cooperative = gather && strcmp(gather, "1") == 0;
        BOOL supports_parallel_mass_sum = NO;
        if (@available(macOS 11.0, *))
            supports_parallel_mass_sum = [device supportsFamily:MTLGPUFamilyApple7];
        const BOOL parallel_mass_sum = mass_sum ? strcmp(mass_sum, "1") == 0
            : supports_parallel_mass_sum && nodes >= DenseMassDefaultNodes && !request_cooperative;
        if (parallel_mass_sum && !supports_parallel_mass_sum)
            return failure(error, error_size, @"Parallel mass reduction requires an Apple family 7 or newer GPU");
        const uint32_t cooperative_masses = !parallel_mass_sum && request_cooperative;
        const char *overlap = getenv("BUILD_GRAPH_METAL_OVERLAP_MASS_GRIDS");
        const BOOL overlap_mass_grids = parallel_mass_sum && (overlap ? strcmp(overlap, "1") == 0
            : nodes >= DenseMassDefaultNodes);
        const char *tiles = getenv("BUILD_GRAPH_METAL_FINE_TILE_MASKS");
        const BOOL fine_tile_masks = tiles && strcmp(tiles, "1") == 0;
        const char *records = getenv("BUILD_GRAPH_METAL_RECORDS_PER_SAMPLE");
        const BOOL records_per_sample = records && strcmp(records, "1") == 0;
        const char *stage_profile = getenv("BUILD_GRAPH_METAL_PROFILE_STAGES");
        const char *mass_loads = getenv("BUILD_GRAPH_METAL_BATCH_MASS_LOADS");
        const BOOL batch_mass_loads = !mass_loads || strcmp(mass_loads, "1") == 0;
        const char *spring_grouping = getenv("BUILD_GRAPH_METAL_GROUP_SPRINGS");
        const BOOL group_springs = link_count && spring_grouping && strcmp(spring_grouping, "1") == 0;
        const char *spring_loads = getenv("BUILD_GRAPH_METAL_BATCH_SPRING_LOADS");
        const BOOL batch_spring_loads = link_count && (!spring_loads || strcmp(spring_loads, "1") == 0);
        const char *spring_batch_width = getenv("BUILD_GRAPH_METAL_SPRING_BATCH_WIDTH");
        const BOOL wide_spring_batches = batch_spring_loads && (!spring_batch_width || strcmp(spring_batch_width, "8") == 0);
        const char *spring_targets = getenv("BUILD_GRAPH_METAL_GATHER_SPRING_TARGETS");
        const NSUInteger record_count = (NSUInteger)nodes * LevelCount;
        const NSUInteger record_bytes = record_count * sizeof(uint32_t) * 2;
        const NSUInteger pass_links[] = {
            offsets[nodes] - offsets[0],
            offsets[2 * nodes + 1] - offsets[nodes + 1]
        };
        const NSUInteger gather_bytes = MAX(pass_links[0], pass_links[1]) * sizeof(CosmosPoint);
        const BOOL gather_spring_targets = link_count && (spring_targets ? strcmp(spring_targets, "1") == 0
            : nodes >= SpringGatherDefaultNodes && gather_bytes <= record_bytes);
        const char *spring_quotient = getenv("BUILD_GRAPH_METAL_CHECK_SPRING_QUOTIENT");
        const BOOL check_spring_quotient = batch_spring_loads && spring_quotient && strcmp(spring_quotient, "1") == 0;
        const char *mass_scaling = getenv("BUILD_GRAPH_METAL_POWER_OF_TWO_MASS");
        const BOOL power_of_two_mass = mass_scaling && strcmp(mass_scaling, "1") == 0;
        const char *split = getenv("BUILD_GRAPH_METAL_PARALLEL_REPULSION");
        const BOOL parallel_repulsion = split ? strcmp(split, "1") == 0 : nodes >= SplitRepulsionDefaultNodes;
        const char *stencils = getenv("BUILD_GRAPH_METAL_REPULSION_STENCILS");
        const BOOL repulsion_stencils = stencils ? strcmp(stencils, "1") == 0 : nodes >= SplitRepulsionDefaultNodes;
        const char *width = getenv("BUILD_GRAPH_METAL_FORCE_GROUP_SIZE");
        NSUInteger force_group_size = GroupSize;
        if (width && strcmp(width, "64") == 0) force_group_size = 64;
        if (width && strcmp(width, "128") == 0) force_group_size = 128;
        if (profile) {
            fprintf(stderr, "metal cooperative_masses %u\n", cooperative_masses);
            fprintf(stderr, "metal fine_tile_masks %d\n", (int)fine_tile_masks);
            fprintf(stderr, "metal records_per_sample %d\n", (int)records_per_sample);
            fprintf(stderr, "metal batch_mass_loads %d\n", (int)batch_mass_loads);
            fprintf(stderr, "metal group_springs %d\n", (int)group_springs);
            fprintf(stderr, "metal batch_spring_loads %d\n", (int)batch_spring_loads);
            fprintf(stderr, "metal spring_batch_width %d\n", wide_spring_batches ? 8 : batch_spring_loads ? 4 : 0);
            fprintf(stderr, "metal gather_spring_targets %d\n", (int)gather_spring_targets);
            fprintf(stderr, "metal parallel_repulsion %d\n", (int)parallel_repulsion);
            fprintf(stderr, "metal repulsion_stencils %d\n", (int)repulsion_stencils);
            fprintf(stderr, "metal parallel_mass_sum %d\n", (int)parallel_mass_sum);
            fprintf(stderr, "metal overlap_mass_grids %d\n", (int)overlap_mass_grids);
            fprintf(stderr, "metal power_of_two_mass %d\n", (int)power_of_two_mass);
            fprintf(stderr, "metal check_spring_quotient %d\n", (int)check_spring_quotient);
            fprintf(stderr, "metal force_group_size %lu\n", (unsigned long)force_group_size);
        }
        if (phase) phase_start = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);

        NSString *source = [[NSString alloc] initWithBytes:shader length:shader_len encoding:NSUTF8StringEncoding];
        MTLCompileOptions *options = [MTLCompileOptions new];
        options.preprocessorMacros = @{
            @"FIELD_FINE_TILE_MASKS": @((int)fine_tile_masks),
            @"FIELD_RECORDS_PER_SAMPLE": @((int)records_per_sample),
            @"FIELD_BATCH_MASS_LOADS": @((int)batch_mass_loads),
            @"FIELD_GROUP_SPRINGS": @((int)group_springs),
            @"FIELD_BATCH_SPRING_LOADS": @((int)batch_spring_loads),
            @"FIELD_WIDE_SPRING_BATCHES": @((int)wide_spring_batches),
            @"FIELD_GATHER_SPRING_TARGETS": @((int)gather_spring_targets),
            @"FIELD_PARALLEL_REPULSION": @((int)parallel_repulsion),
            @"FIELD_REPULSION_STENCILS": @((int)repulsion_stencils),
            @"FIELD_PARALLEL_MASS_SUM": @((int)parallel_mass_sum),
            @"FIELD_OVERLAP_MASS_GRIDS": @((int)overlap_mass_grids),
            @"FIELD_POWER_OF_TWO_MASS": @((int)power_of_two_mass),
            @"FIELD_CHECK_SPRING_QUOTIENT": @((int)check_spring_quotient)
        };
#if __MAC_OS_X_VERSION_MAX_ALLOWED >= 150000
        if (@available(macOS 15.0, *)) {
            options.mathMode = MTLMathModeSafe;
            options.mathFloatingPointFunctions = MTLMathFloatingPointFunctionsPrecise;
        } else
#endif
        {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
            options.fastMathEnabled = NO;
#pragma clang diagnostic pop
        }
        NSError *detail = nil;
        id<MTLLibrary> library = [device newLibraryWithSource:source options:options error:&detail];
        mark_phase(phase, "shader_compile");
        if (!library) return failure(error, error_size, detail.localizedDescription ?: @"Metal shader compilation failed");
        NSArray<NSString *> *names = @[
            @"gravity", @"make_records", @"radix_histogram", @"radix_prefix",
            @"radix_scatter", @"build_masses", @"build_coarse_masses", @"build_dense_masses", @"repulse",
            @"combine_repulsion", @"gather_spring_targets", @"springs"
        ];
        id<MTLComputePipelineState> pipelines[KernelCount];
        for (NSUInteger i = 0; i < KernelCount; ++i) {
            if (i == CoarseMasses && !cooperative_masses) continue;
            if (i == DenseMasses && (!parallel_mass_sum || overlap_mass_grids)) continue;
            if (i == CombineRepulsion && !parallel_repulsion) continue;
            if (i == GatherSpringTargets && !gather_spring_targets) continue;
            id<MTLFunction> function = [library newFunctionWithName:names[i]];
            if (!function) return failure(error, error_size, [@"Missing Metal kernel " stringByAppendingString:names[i]]);
            pipelines[i] = [device newComputePipelineStateWithFunction:function error:&detail];
            if (!pipelines[i]) return failure(error, error_size, detail.localizedDescription ?: @"Metal pipeline creation failed");
            NSUInteger threads = (i == Masses || i == Repulsion || i == CombineRepulsion || i == Springs)
                ? force_group_size : GroupSize;
            if (i == DenseMasses) threads = DenseMassWidth;
            if ((i == DenseMasses || (i == Masses && overlap_mass_grids)) &&
                pipelines[i].threadExecutionWidth != DenseMassWidth)
                return failure(error, error_size, @"Parallel mass reduction requires a 32-lane Metal SIMD group");
            if (pipelines[i].maxTotalThreadsPerThreadgroup < threads)
                return failure(error, error_size, @"Metal device does not support the required compute threadgroup size");
        }
        mark_phase(phase, "pipeline_setup");

        const uint32_t node_groups = (nodes + GroupSize - 1) / GroupSize;
        const NSUInteger force_groups = (nodes + force_group_size - 1) / force_group_size;
        const NSUInteger dense_groups = (DenseMassCells * DenseMassWidth + force_group_size - 1) / force_group_size;
        const NSUInteger mass_groups = overlap_mass_grids ? MAX(force_groups, dense_groups) : force_groups;
        NSUInteger table_size = 1;
        while (table_size < record_count * 2) table_size <<= 1;
        const Config cfg = {nodes, node_groups, (uint32_t)(table_size - 1), cooperative_masses};
        const NSUInteger point_bytes = (NSUInteger)nodes * sizeof(CosmosPoint);
        const NSUInteger gather_groups[] = {
            (pass_links[0] + GroupSize - 1) / GroupSize,
            (pass_links[1] + GroupSize - 1) / GroupSize
        };
        const NSUInteger mass_bytes = table_size * sizeof(float) * 4;
        // Three words per tile over the 1024 through 8192 grids.
        const NSUInteger tile_bytes = FineTileWords * sizeof(uint32_t);
        if (mass_bytes > device.maxBufferLength || record_bytes > device.maxBufferLength
            || (fine_tile_masks && tile_bytes > device.maxBufferLength)
            || (gather_spring_targets && gather_bytes > device.maxBufferLength))
            return failure(error, error_size, @"Field exceeds the Metal device's buffer limit");

        id<MTLCommandQueue> queue = [device newCommandQueue];
        id<MTLBuffer> current = [device newBufferWithBytes:points length:point_bytes options:MTLResourceStorageModeShared];
        id<MTLBuffer> spare = [device newBufferWithLength:point_bytes options:MTLResourceStorageModeShared];
        id<MTLBuffer> sample_order = [device newBufferWithBytes:order length:(NSUInteger)nodes * sizeof(uint32_t) options:MTLResourceStorageModeShared];
        id<MTLBuffer> noise = [device newBufferWithBytes:jitter length:point_bytes options:MTLResourceStorageModeShared];
        id<MTLBuffer> row_offsets = [device newBufferWithBytes:offsets length:2 * ((NSUInteger)nodes + 1) * sizeof(uint32_t) options:MTLResourceStorageModeShared];
        id<MTLBuffer> springs = link_count ? [device newBufferWithBytes:links length:(NSUInteger)link_count * sizeof(Link) options:MTLResourceStorageModeShared] : nil;
        id<MTLBuffer> spring_order = group_springs ? make_spring_order(device, offsets, nodes) : nil;
        id<MTLBuffer> records_a = [device newBufferWithLength:record_bytes options:MTLResourceStorageModePrivate];
        id<MTLBuffer> records_b = [device newBufferWithLength:record_bytes options:MTLResourceStorageModePrivate];
        id<MTLBuffer> local_ranks = [device newBufferWithLength:record_count * sizeof(uint8_t) options:MTLResourceStorageModePrivate];
        id<MTLBuffer> histogram = [device newBufferWithLength:(NSUInteger)node_groups * LevelCount * RadixDigits * sizeof(uint32_t) options:MTLResourceStorageModePrivate];
        // One extra word holds the last epoch with a node outside the central cells.
        id<MTLBuffer> keys = [device newBufferWithLength:(table_size + 1) * sizeof(uint32_t) options:MTLResourceStorageModePrivate];
        id<MTLBuffer> masses = [device newBufferWithLength:mass_bytes options:MTLResourceStorageModePrivate];
        id<MTLBuffer> occupancy = fine_tile_masks
            ? [device newBufferWithLength:tile_bytes options:MTLResourceStorageModePrivate] : nil;
        id<MTLBuffer> staged_targets = nil;
        if (gather_spring_targets) {
            // Radix records have no readers left when the spring passes start.
            staged_targets = gather_bytes <= record_bytes ? records_a
                : [device newBufferWithLength:gather_bytes options:MTLResourceStorageModePrivate];
        }
        if (!queue || !current || !spare || !sample_order || !noise || !row_offsets
            || (link_count && !springs) || !records_a || !records_b || !local_ranks
            || !histogram || !keys || !masses || (fine_tile_masks && !occupancy)
            || (group_springs && !spring_order) || (gather_spring_targets && !staged_targets))
            return failure(error, error_size, @"Metal could not allocate the Field solver buffers");
        mark_phase(phase, "buffer_setup");

        const NSUInteger stages = link_count ? StageCount : StageSprings;
        const NSUInteger batches = (tick_count + TickBatch - 1) / TickBatch;
        id<MTLCounterSampleBuffer> stage_samples = stage_profile && strcmp(stage_profile, "1") == 0
            ? make_stage_samples(device, 2 * stages * batches) : nil;
        MTLTimestamp cpu_start = 0, gpu_start = 0;
        if (stage_samples) [device sampleTimestamps:&cpu_start gpuTimestamp:&gpu_start];
        NSMutableArray<id<MTLCommandBuffer>> *pending = [NSMutableArray new];
        for (size_t start = 0; start < tick_count; start += TickBatch) {
            @autoreleasepool {
                const size_t last = MIN(start + TickBatch, tick_count);
                id<MTLCommandBuffer> commands = [queue commandBuffer];
                if (profile) commands.label = [NSString stringWithFormat:@"Cosmos ticks %zu to %zu", start + 1, last];
                id<MTLBlitCommandEncoder> clear = [commands blitCommandEncoder];
                if (!clear) return failure(error, error_size, @"Metal could not encode the grid reset");
                if (profile) clear.label = @"Clear mass table keys";
                // Epochs distinguish the grids from each tick. Clear the hash
                // keys only at the start of each command buffer.
                [clear fillBuffer:keys range:NSMakeRange(0, keys.length) value:0];
                if (occupancy && start % TileEpochTicks == 0)
                    [clear fillBuffer:occupancy range:NSMakeRange(0, occupancy.length) value:0];
                [clear endEncoding];
                id<MTLComputeCommandEncoder> compute = nil;

#define USE(kernel) [compute setComputePipelineState:pipelines[kernel]]
#define BUFFER(i, object) [compute setBuffer:(object) offset:0 atIndex:(i)]
#define VALUE(i, object) [compute setBytes:&(object) length:sizeof(object) atIndex:(i)]
#define NEXT_PROFILE_STAGE(stage) do { \
    if (sample_tick) { \
        [compute endEncoding]; \
        compute = stage_encoder(commands, stage_samples, sample_base + 2 * (stage)); \
        if (!compute) return failure(error, error_size, @"Metal could not encode a profiled stage"); \
        bind_shared(compute); \
        BUFFER(CosmosInputPoints, current); \
        BUFFER(CosmosOutputPoints, spare); \
        VALUE(CosmosStep, step); \
    } \
} while (0)

                // The argument table is shared by all dispatches in the encoder.
                void (^bind_shared)(id<MTLComputeCommandEncoder>) = ^(id<MTLComputeCommandEncoder> compute) {
                    VALUE(CosmosConfig, cfg);
                    BUFFER(CosmosSampleOrder, sample_order);
                    BUFFER(CosmosJitter, noise);
                    BUFFER(CosmosRecordsA, records_a);
                    BUFFER(CosmosRecordsB, records_b);
                    BUFFER(CosmosLocalRanks, local_ranks);
                    BUFFER(CosmosHistogram, histogram);
                    BUFFER(CosmosHashKeys, keys);
                    BUFFER(CosmosCellMasses, masses);
                    if (occupancy) BUFFER(CosmosFineTiles, occupancy);
                    if (link_count) {
                        BUFFER(CosmosSpringOffsets, row_offsets);
                        BUFFER(CosmosSpringLinks, springs);
                    }
                    if (spring_order) BUFFER(CosmosSpringOrder, spring_order);
                    if (staged_targets) BUFFER(CosmosSpringTargets, staged_targets);
                    // Once both mass kernels finish, radix records are dead until the next tick.
                    if (parallel_repulsion) BUFFER(CosmosLevelForces, records_b);
                };

                for (size_t tick = start; tick < last; ++tick) {
                    const Forces f = forces[tick];
                    const Step step = {f.gravity, f.repulsion, f.spring,
                                       (uint32_t)(tick - start + 1), (uint32_t)(tick % TileEpochTicks + 1)};
                    // Profile one tick near the middle of each command buffer.
                    const BOOL sample_tick = stage_samples && tick == start + (last - start) / 2;
                    const NSUInteger sample_base = (start / TickBatch) * 2 * stages;
                    if (sample_tick || !compute) {
                        [compute endEncoding];
                        compute = stage_encoder(commands, sample_tick ? stage_samples : nil, sample_base);
                        if (!compute) return failure(error, error_size, @"Metal could not encode the solver");
                        if (profile) compute.label = @"Cosmos layout";
                        bind_shared(compute);
                    }

                    USE(Gravity);
                    BUFFER(CosmosInputPoints, current);
                    BUFFER(CosmosOutputPoints, spare);
                    VALUE(CosmosStep, step);
                    dispatch(compute, node_groups, 1);

                    NEXT_PROFILE_STAGE(StageRecords);
                    USE(Records);
                    dispatch(compute, node_groups, records_per_sample ? 1 : LevelCount);

                    NEXT_PROFILE_STAGE(StageRadix);
                    id<MTLBuffer> input = records_a;
                    id<MTLBuffer> output = records_b;
                    // Each level occupies an independent segment. A level's
                    // local cell key has two bits per subdivision.
                    for (uint32_t shift = 0; shift < 2 * LastLevel; shift += RadixBits) {
                        const uint32_t first_level = MAX((uint32_t)FirstLevel, shift / 2 + 1);
                        const SortPass pass = {shift, first_level - FirstLevel, step.epoch};
                        const NSUInteger active = LevelCount - pass.first_grid;

                        USE(Histogram);
                        BUFFER(CosmosSortInput, input);
                        BUFFER(CosmosSortOutput, output);
                        VALUE(CosmosSortPass, pass);
                        dispatch(compute, node_groups, active);

                        USE(Prefix);
                        dispatch(compute, 1, active);

                        USE(Scatter);
                        dispatch(compute, node_groups, active);
                        id<MTLBuffer> swap = input;
                        input = output;
                        output = swap;
                    }

                    NEXT_PROFILE_STAGE(StageMasses);
                    USE(Masses);
                    dispatch_sized(compute, mass_groups, LevelCount + (overlap_mass_grids ? 1 : 0), force_group_size);
                    if (cooperative_masses) {
                        USE(CoarseMasses);
                        dispatch(compute, CooperativeCells, 1);
                    }
                    if (parallel_mass_sum && !overlap_mass_grids) {
                        USE(DenseMasses);
                        dispatch_sized(compute, DenseMassCells, 1, DenseMassWidth);
                    }

                    NEXT_PROFILE_STAGE(StageRepulsion);
                    USE(Repulsion);
                    dispatch_sized(compute, force_groups, parallel_repulsion ? LevelCount : 1, force_group_size);
                    if (parallel_repulsion) {
                        USE(CombineRepulsion);
                        dispatch_sized(compute, force_groups, 1, force_group_size);
                    }

                    if (link_count) {
                        NEXT_PROFILE_STAGE(StageSprings);
                        for (uint32_t pass = 0; pass < 2; ++pass) {
                            BUFFER(CosmosInputPoints, pass == 0 ? spare : current);
                            BUFFER(CosmosOutputPoints, pass == 0 ? current : spare);
                            VALUE(CosmosSpringPass, pass);
                            if (gather_spring_targets && gather_groups[pass]) {
                                USE(GatherSpringTargets);
                                dispatch(compute, gather_groups[pass], 1);
                            }
                            USE(Springs);
                            dispatch_sized(compute, force_groups, 1, force_group_size);
                        }
                    }
                    id<MTLBuffer> swap = current;
                    current = spare;
                    spare = swap;
                    if (sample_tick) {
                        [compute endEncoding];
                        compute = nil;
                    }
                }
#undef NEXT_PROFILE_STAGE
#undef VALUE
#undef BUFFER
#undef USE
                [compute endEncoding];
                [commands commit];
                [pending addObject:commands];
            }
        }
        mark_phase(phase, "encode_submit");
        [pending.lastObject waitUntilCompleted];
        mark_phase(phase, "wait_after_submit");
        double gpu_seconds = 0;
        NSUInteger gpu_samples = 0;
        for (id<MTLCommandBuffer> commands in pending) {
            if (commands.status != MTLCommandBufferStatusCompleted)
                return failure(error, error_size, commands.error.localizedDescription ?: @"Metal compute command failed");
            if (profile) {
                double start = commands.GPUStartTime;
                double end = commands.GPUEndTime;
                if (start > 0 && end >= start) {
                    gpu_seconds += end - start;
                    ++gpu_samples;
                }
            }
        }
        if (stage_samples) report_stages(device, stage_samples, cpu_start, gpu_start, stages, batches, tick_count);
        if (profile) {
            fprintf(stderr, "metal ticks %zu, command buffers timed %lu/%lu\n",
                    tick_count, (unsigned long)gpu_samples, (unsigned long)pending.count);
            if (gpu_samples)
                fprintf(stderr, "metal gpu_command_buffers %.3f ms\n", gpu_seconds * 1000);
            phase_start = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        }
        // Cosmos presents the frame before the final force update.
        memcpy(points, spare.contents, point_bytes);
        mark_phase(phase, "copy_back");
        return 0;
    }
}
