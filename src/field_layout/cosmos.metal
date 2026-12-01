#include <metal_stdlib>
#ifndef BUILD_GRAPH_METAL_BINDINGS_H
#include "metal_bindings.h"
#endif
using namespace metal;

constant uint group_size = CosmosThreadsPerGroup;
constant uint radix_bits = 4;
constant uint digits = 16;
constant uint first_level = 2;
constant uint cooperative_level = 3;
constant uint last_level = 13;
constant uint invalid_key = 0xffffffffu;
#if FIELD_PARALLEL_MASS_SUM
constant uint dense_first_level = 3;
constant uint dense_last_level = 5;
constant uint dense_min_samples = 1024;
constant uint dense_lane_count = 32;
constant uint dense_cell_count = 64u + 256u + 1024u;
#endif

struct Config {
    uint nodes;
    uint groups;
    uint table_mask;
    uint cooperative_masses;
};

struct Step {
    float gravity;
    float repulsion;
    float spring;
    uint epoch;
    uint tile_epoch;
};

struct SortPass {
    uint shift;
    uint first_grid;
    uint epoch;
};

struct Link {
    uint target;
    float bias;
    float strength;
    float rest;
};

static float2 advance_point(float2 point, float2 force) {
    return clamp(point + 0.9f * force, float2(0.0f), float2(8192.0f));
}

static uint cell_key(uint level, uint col, uint row) {
    uint side = 1u << level;
    uint start = (side * side - 16u) / 3u;
    return start + row * side + col;
}

// The word after the hash table records the most recent tick with a node
// outside the central two rows or columns of the 4 by 4 grid.
static bool omit_coarsest(device atomic_uint *keys, constant Config &cfg, uint epoch) {
    return atomic_load_explicit(&keys[cfg.table_mask + 1u], memory_order_relaxed) != epoch;
}

kernel void gravity(device float2 *points [[buffer(CosmosInputPoints)]],
                    constant Config &cfg [[buffer(CosmosConfig)]],
                    constant Step &step [[buffer(CosmosStep)]],
                    device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                    uint i [[thread_position_in_grid]],
                    uint simd_lane [[thread_index_in_simdgroup]]) {
    bool outer_cell = false;
    if (i < cfg.nodes) {
        float2 current = points[i];
        float2 point = advance_point(current, (float2(4096.0f) - current) * step.gravity);
        points[i] = point;
        // The half-unit margin keeps the force-window arithmetic clear of
        // rounding at the outer boundaries of the central cells.
        outer_cell = !(point.x >= 2048.5f && point.x <= 6143.5f &&
                       point.y >= 2048.5f && point.y <= 6143.5f);
    }
    bool group_has_outer_cell = simd_any(outer_cell);
    if (simd_lane == 0u && group_has_outer_cell)
        atomic_store_explicit(&keys[cfg.table_mask + 1u], step.epoch, memory_order_relaxed);
}

kernel void make_records(const device float2 *points [[buffer(CosmosInputPoints)]],
                         const device uint *order [[buffer(CosmosSampleOrder)]],
                         device uint2 *records [[buffer(CosmosRecordsA)]],
                         constant Config &cfg [[buffer(CosmosConfig)]],
                         device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                         constant Step &step [[buffer(CosmosStep)]],
                         uint2 position [[thread_position_in_grid]]) {
    if (position.x >= cfg.nodes) return;
#if FIELD_RECORDS_PER_SAMPLE
    uint point = order[position.x];
    uint2 cell = uint2(points[point]);
    uint side = 1u << last_level;
    bool inside = cell.x < side && cell.y < side;
    uint first = first_level + uint(omit_coarsest(keys, cfg, step.epoch));

    // Each iteration writes the same consecutive sample indices for one level.
    for (uint level = last_level; level >= first; --level) {
        uint key = inside ? cell.y * side + cell.x : invalid_key;
        records[(level - first_level) * cfg.nodes + position.x] = uint2(key, point);
        cell = cell >> 1u;
        side >>= 1u;
    }
#else
    if (position.y == 0u && omit_coarsest(keys, cfg, step.epoch)) return;
    uint level = first_level + position.y;
    uint point = order[position.x];
    uint2 cell = uint2(points[point]) >> (last_level - level);
    uint side = 1u << level;
    uint key = (cell.x < side && cell.y < side) ? cell.y * side + cell.x : invalid_key;
    records[position.y * cfg.nodes + position.x] = uint2(key, point);
#endif
}

// Each radix pass scans records in input order, including the order within a
// threadgroup. Ties therefore keep the original mass sample rank.
kernel void radix_histogram(const device uint2 *input [[buffer(CosmosSortInput)]],
                            device uint *offsets [[buffer(CosmosHistogram)]],
                            device uchar *local_ranks [[buffer(CosmosLocalRanks)]],
                            constant Config &cfg [[buffer(CosmosConfig)]],
                            constant SortPass &pass [[buffer(CosmosSortPass)]],
                            device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                            uint lane [[thread_index_in_threadgroup]],
                            uint2 group [[threadgroup_position_in_grid]]) {
    // The epoch is fixed after gravity, so this decision is uniform across
    // each threadgroup before any thread reaches a barrier.
    uint grid = pass.first_grid + group.y;
    if (grid == 0u && omit_coarsest(keys, cfg, pass.epoch)) return;
    threadgroup atomic_uint masks[16 * 8];
    if (lane < 16u * 8u) atomic_store_explicit(&masks[lane], 0u, memory_order_relaxed);
    threadgroup_barrier(mem_flags::mem_threadgroup);

    uint i = group.x * group_size + lane;
    uint record = grid * cfg.nodes + i;
    uint word = lane / 32u;
    uint bit = 1u << (lane % 32u);
    uint digit = 0u;
    if (i < cfg.nodes) {
        digit = (input[record].x >> pass.shift) & (digits - 1u);
        atomic_fetch_or_explicit(&masks[digit * 8u + word], bit, memory_order_relaxed);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    if (lane < digits) {
        uint count = 0u;
        for (uint w = 0u; w < 8u; ++w)
            count += popcount(atomic_load_explicit(&masks[lane * 8u + w], memory_order_relaxed));
        offsets[(grid * digits + lane) * cfg.groups + group.x] = count;
    }
    if (i < cfg.nodes) {
        uint rank = 0u;
        for (uint w = 0u; w < word; ++w)
            rank += popcount(atomic_load_explicit(&masks[digit * 8u + w], memory_order_relaxed));
        uint same_word = atomic_load_explicit(&masks[digit * 8u + word], memory_order_relaxed);
        // At most 255 earlier lanes can have this digit.
        local_ranks[record] = uchar(rank + popcount(same_word & (bit - 1u)));
    }
}

kernel void radix_prefix(device uint *offsets [[buffer(CosmosHistogram)]],
                         constant Config &cfg [[buffer(CosmosConfig)]],
                         constant SortPass &pass [[buffer(CosmosSortPass)]],
                         device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                         uint lane [[thread_index_in_threadgroup]],
                         uint2 position [[threadgroup_position_in_grid]]) {
    uint grid = pass.first_grid + position.y;
    if (grid == 0u && omit_coarsest(keys, cfg, pass.epoch)) return;
    threadgroup uint scan[256];
    threadgroup uint digit_bases[16];
    const uint lanes_per_digit = group_size / digits;
    uint digit = lane / lanes_per_digit;
    uint digit_lane = lane % lanes_per_digit;
    uint digit_start = grid * digits;
    uint offset_start = (digit_start + digit) * cfg.groups;
    uint width = (cfg.groups + lanes_per_digit - 1u) / lanes_per_digit;
    uint first = digit_lane * width;
    uint last = min(first + width, cfg.groups);
    uint total = 0u;
    for (uint group = first; group < last; ++group) {
        uint at = offset_start + group;
        uint count = offsets[at];
        offsets[at] = total;
        total += count;
    }
    scan[lane] = total;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint distance = 1u; distance < lanes_per_digit; distance *= 2u) {
        uint previous = digit_lane >= distance ? scan[lane - distance] : 0u;
        threadgroup_barrier(mem_flags::mem_threadgroup);
        scan[lane] += previous;
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
    // Each digit's totals are already in this threadgroup. Include earlier
    // digits in the offsets shared by every scatter thread.
    if (digit_lane == 0u) {
        uint base = 0u;
        for (uint d = 0u; d < digit; ++d)
            base += scan[(d + 1u) * lanes_per_digit - 1u];
        digit_bases[digit] = base;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint base = digit_bases[digit] + (digit_lane == 0u ? 0u : scan[lane - 1u]);
    for (uint group = first; group < last; ++group)
        offsets[offset_start + group] += base;
}

kernel void radix_scatter(const device uint2 *input [[buffer(CosmosSortInput)]],
                          device uint2 *output [[buffer(CosmosSortOutput)]],
                          const device uint *offsets [[buffer(CosmosHistogram)]],
                          const device uchar *local_ranks [[buffer(CosmosLocalRanks)]],
                          constant Config &cfg [[buffer(CosmosConfig)]],
                          constant SortPass &pass [[buffer(CosmosSortPass)]],
                          device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                          uint2 position [[thread_position_in_grid]]) {
    uint i = position.x;
    if (i >= cfg.nodes) return;
    uint grid = pass.first_grid + position.y;
    if (grid == 0u && omit_coarsest(keys, cfg, pass.epoch)) return;
    uint record_start = grid * cfg.nodes;
    uint digit_start = grid * digits;
    uint2 item = input[record_start + i];
    uint digit = (item.x >> pass.shift) & (digits - 1u);
    uint group = i / group_size;
    uint offset = offsets[(digit_start + digit) * cfg.groups + group];
    output[record_start + offset + uint(local_ranks[record_start + i])] = item;
}

static uint hash_slot(uint key, uint mask) {
    uint hash = key * 0x9e3779b9u;
    hash ^= hash >> 16u;
    return hash & mask;
}

#if FIELD_FINE_TILE_MASKS
constant uint fine_tile_level = 10;
constant uint tile_payload_mask = 0x00ffffffu;

static uint fine_tile_offset(uint level, uint tile_x, uint tile_y) {
    uint tiles_per_side = 1u << (level - 3u);
    uint first_side = 1u << (fine_tile_level - 3u);
    uint first = (tiles_per_side * tiles_per_side - first_side * first_side) / 3u;
    return (first + tile_y * tiles_per_side + tile_x) * 3u;
}

static void mark_fine_cell(device atomic_uint *tiles, uint level, uint x, uint y, uint epoch) {
    uint cell = (y & 7u) * 8u + (x & 7u);
    uint bit = 1u << (cell % 24u);
    uint word = fine_tile_offset(level, x >> 3u, y >> 3u) + cell / 24u;
    uint expected = atomic_load_explicit(&tiles[word], memory_order_relaxed);
    for (;;) {
        uint current = (expected >> 24u) == epoch ? expected : (epoch << 24u);
        if (atomic_compare_exchange_weak_explicit(&tiles[word], &expected, current | bit,
                                                  memory_order_relaxed, memory_order_relaxed)) return;
    }
}

static uint fine_tile_word(device atomic_uint *tiles, uint word, uint epoch) {
    uint packed = atomic_load_explicit(&tiles[word], memory_order_relaxed);
    return (packed >> 24u) == epoch ? packed & tile_payload_mask : 0u;
}

static ulong fine_tile_bits(device atomic_uint *tiles, uint level, uint x, uint y, uint epoch) {
    uint first = fine_tile_offset(level, x, y);
    return ulong(fine_tile_word(tiles, first, epoch))
         | (ulong(fine_tile_word(tiles, first + 1u, epoch)) << 24u)
         | (ulong(fine_tile_word(tiles, first + 2u, epoch)) << 48u);
}

static ulong fine_tile_column(device atomic_uint *tiles, uint level, uint x, uint y,
                              uint row_offset, bool crosses_row, uint epoch) {
    ulong bits = fine_tile_bits(tiles, level, x, y, epoch) >> (row_offset * 8u);
    if (crosses_row)
        bits |= fine_tile_bits(tiles, level, x, y + 1u, epoch) << ((8u - row_offset) * 8u);
    return bits;
}

// Place the window's top-left cell in bit zero, with eight bits per row.
// The caller limits the window to eight rows and eight columns.
static ulong fine_window_bits(device atomic_uint *tiles, uint level,
                              uint left, uint top, uint right, uint bottom, uint epoch) {
    uint x = left >> 3u;
    uint y = top >> 3u;
    uint col_offset = left & 7u;
    uint row_offset = top & 7u;
    bool crosses_row = ((bottom - 1u) >> 3u) != y;
    ulong left_bits = fine_tile_column(tiles, level, x, y, row_offset, crosses_row, epoch);
    ulong left_columns = 0x0101010101010101ul * ulong(0xffu >> col_offset);
    ulong bits = (left_bits >> col_offset) & left_columns;
    if (((right - 1u) >> 3u) != x) {
        ulong right_bits = fine_tile_column(tiles, level, x + 1u, y, row_offset, crosses_row, epoch);
        bits |= (right_bits << (8u - col_offset)) & ~left_columns;
    }
    return bits;
}
#endif

static const device uint2 *sorted_records(const device uint2 *records_a,
                                         const device uint2 *records_b,
                                         uint level, uint nodes) {
    uint pass_count = (2u * level + radix_bits - 1u) / radix_bits;
    const device uint2 *records = (pass_count & 1u) ? records_b : records_a;
    return records + (level - first_level) * nodes;
}

static inline float2 mean_position(float2 sum, uint count) {
#if FIELD_POWER_OF_TWO_MASS
    // Division by a power of two is exact scaling by its reciprocal.
    if ((count & (count - 1u)) == 0u) {
        uint log_count = 31u - clz(count);
        return sum * as_type<float>((127u - log_count) << 23u);
    }
#endif
    return sum / float(count);
}

static void store_mass(uint key, float2 sum, uint count,
                       device atomic_uint *keys, device float4 *masses,
                       constant Config &cfg, constant Step &step) {
    if (count == 0u) return;
    uint slot = hash_slot(key, cfg.table_mask);
    uint stamp = (step.epoch << 27u) | (key + 1u);
    for (;;) {
        uint previous = atomic_load_explicit(&keys[slot], memory_order_relaxed);
        if ((previous >> 27u) == step.epoch) {
            slot = (slot + 1u) & cfg.table_mask;
        } else if (atomic_compare_exchange_weak_explicit(&keys[slot], &previous, stamp,
                                                         memory_order_relaxed, memory_order_relaxed)) {
            masses[slot] = float4(mean_position(sum, count), float(count), 0.0f);
            return;
        }
    }
}

static uint lower_bound_cell(const device uint2 *records, uint nodes, uint key, uint mask) {
    uint first = 0u;
    uint last = nodes;
    while (first < last) {
        uint middle = first + (last - first) / 2u;
        if ((records[middle].x & mask) < key) {
            first = middle + 1u;
        } else {
            last = middle;
        }
    }
    return first;
}

#if FIELD_PARALLEL_MASS_SUM
static inline void reduce_dense_mass(const device float2 *points,
                                     const device uint2 *records_a, const device uint2 *records_b,
                                     device atomic_uint *keys, device float4 *masses,
                                     constant Config &cfg, constant Step &step, uint cell, ushort lane) {
    const uint level = cell < 64u ? 3u : cell < 320u ? 4u : 5u;
    const uint side = 1u << level, mask = side * side - 1u;
    const uint local = cell - (side * side - 64u) / 3u;
    // The highest cell shares a sort key with clipped samples and stays scalar.
    if (local == mask) return;
    const device uint2 *records = sorted_records(records_a, records_b, level, cfg.nodes);
    uint first = 0u, last = 0u;
    if (lane == 0u) {
        first = lower_bound_cell(records, cfg.nodes, local, mask);
        last = lower_bound_cell(records, cfg.nodes, local + 1u, mask);
    }
    first = simd_broadcast_first(first);
    last = simd_broadcast_first(last);
    if (last - first < dense_min_samples) return;

    float2 sum = float2(0.0f);
    uint i = first;
    for (; last - i >= dense_lane_count; i += dense_lane_count) {
        float2 sample = points[records[i + lane].y];
        uint bits_x = as_type<uint>(sum.x), bits_y = as_type<uint>(sum.y);
        uint exponent_x = bits_x >> 23u, exponent_y = bits_y >> 23u;
        if (exponent_x >= 143u && exponent_x <= 156u &&
            exponent_y >= 143u && exponent_y <= 156u) {
            float x = sample.x * as_type<float>((277u - exponent_x) << 23u);
            float y = sample.y * as_type<float>((277u - exponent_y) << 23u);
            float rounded_x = rint(x), rounded_y = rint(y);
            // If neither coordinate hits a midpoint or changes exponent,
            // the sequential additions are integer increments in ULPs.
            if (!simd_any(fabs(x - rounded_x) == 0.5f || fabs(y - rounded_y) == 0.5f)) {
                uint dx = simd_sum(uint(rounded_x)), dy = simd_sum(uint(rounded_y));
                const uint fraction_mask = 0x007fffffu;
                if (dx <= fraction_mask - (bits_x & fraction_mask) &&
                    dy <= fraction_mask - (bits_y & fraction_mask)) {
                    sum = float2(as_type<float>(bits_x + dx), as_type<float>(bits_y + dy));
                    continue;
                }
            }
        }
        // Preserve the original order across exponent changes and ties.
        for (ushort j = 0; j < dense_lane_count; ++j)
            sum += simd_shuffle(sample, j);
    }
    if (lane == 0u) {
        for (; i < last; ++i)
            sum += points[records[i].y];
        store_mass(cell + 16u, sum, last - first, keys, masses, cfg, step);
    }
}
#if !FIELD_OVERLAP_MASS_GRIDS
kernel void build_dense_masses(const device float2 *points [[buffer(CosmosInputPoints)]],
                               const device uint2 *records_a [[buffer(CosmosRecordsA)]],
                               const device uint2 *records_b [[buffer(CosmosRecordsB)]],
                               device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                               device float4 *masses [[buffer(CosmosCellMasses)]],
                               constant Config &cfg [[buffer(CosmosConfig)]],
                               constant Step &step [[buffer(CosmosStep)]],
                               uint cell [[threadgroup_position_in_grid]],
                               ushort lane [[thread_index_in_simdgroup]]) {
    reduce_dense_mass(points, records_a, records_b, keys, masses, cfg, step, cell, lane);
}
#endif
#endif

kernel void build_masses(const device float2 *points [[buffer(CosmosInputPoints)]],
                         const device uint2 *records_a [[buffer(CosmosRecordsA)]],
                         const device uint2 *records_b [[buffer(CosmosRecordsB)]],
                         device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                         device float4 *masses [[buffer(CosmosCellMasses)]],
                         constant Config &cfg [[buffer(CosmosConfig)]],
                         constant Step &step [[buffer(CosmosStep)]],
#if FIELD_FINE_TILE_MASKS
                         device atomic_uint *tiles [[buffer(CosmosFineTiles)]],
#endif
#if FIELD_OVERLAP_MASS_GRIDS
                         uint2 group [[threadgroup_position_in_grid]],
                         uint simd_groups [[simdgroups_per_threadgroup]],
                         uint simd_index [[simdgroup_index_in_threadgroup]],
                         uint lane [[thread_index_in_simdgroup]],
#endif
                         uint2 position [[thread_position_in_grid]]) {
    uint grid = position.y;
#if FIELD_OVERLAP_MASS_GRIDS
    // Queue the dense work first so later grid work can run while it reduces.
    if (grid == 0u) {
        uint cell = group.x * simd_groups + simd_index;
        if (cell < dense_cell_count)
            reduce_dense_mass(points, records_a, records_b, keys, masses, cfg, step, cell, ushort(lane));
        return;
    }
    --grid;
#endif
    uint i = position.x;
    if (i >= cfg.nodes) return;
    if (grid == 0u && omit_coarsest(keys, cfg, step.epoch)) return;
    uint level = first_level + grid;
    if (level == cooperative_level && cfg.cooperative_masses != 0u) return;
    const device uint2 *records = sorted_records(records_a, records_b, level, cfg.nodes);

    // A clipped sample sorts with the highest local key. Include it when
    // finding the run boundary, then skip it during mass accumulation.
    uint side = 1u << level;
    uint local_mask = side * side - 1u;
    uint local = records[i].x & local_mask;
    if (i != 0u && (records[i - 1u].x & local_mask) == local) return;

#if FIELD_PARALLEL_MASS_SUM
    if (level >= dense_first_level && level <= dense_last_level && local != local_mask &&
        cfg.nodes - i >= dense_min_samples && records[i + dense_min_samples - 1u].x == local)
        return;
#endif

    // A single thread accumulates each cell's samples in their original order.
    float2 sum = float2(0.0f);
    uint count = 0u;
    uint j = i;
#if FIELD_BATCH_MASS_LOADS
    // A sorted run cannot change key and then change back. The highest
    // local key can also contain clipped records, so use the scalar loop there.
    if (level <= 6u && local != local_mask) {
        for (; cfg.nodes - j >= 8u && records[j + 7u].x == local; j += 8u) {
            float2 a = points[records[j + 0u].y];
            float2 b = points[records[j + 1u].y];
            float2 c = points[records[j + 2u].y];
            float2 d = points[records[j + 3u].y];
            float2 e = points[records[j + 4u].y];
            float2 f = points[records[j + 5u].y];
            float2 g = points[records[j + 6u].y];
            float2 h = points[records[j + 7u].y];
            sum += a;
            sum += b;
            sum += c;
            sum += d;
            sum += e;
            sum += f;
            sum += g;
            sum += h;
            count += 8u;
        }
    }
#endif
    for (; j < cfg.nodes; ++j) {
        uint2 record = records[j];
        if ((record.x & local_mask) != local) break;
        if (record.x != invalid_key) {
            sum += points[record.y];
            ++count;
        }
    }
    uint key = (side * side - 16u) / 3u + local;
    store_mass(key, sum, count, keys, masses, cfg, step);
#if FIELD_FINE_TILE_MASKS
    if (count != 0u && level >= fine_tile_level)
        mark_fine_cell(tiles, level, local & (side - 1u), local >> level, step.tile_epoch);
#endif
}

kernel void build_coarse_masses(const device float2 *points [[buffer(CosmosInputPoints)]],
                                const device uint2 *records_a [[buffer(CosmosRecordsA)]],
                                const device uint2 *records_b [[buffer(CosmosRecordsB)]],
                                device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                                device float4 *masses [[buffer(CosmosCellMasses)]],
                                constant Config &cfg [[buffer(CosmosConfig)]],
                                constant Step &step [[buffer(CosmosStep)]],
                                uint cell [[threadgroup_position_in_grid]],
                                uint lane [[thread_index_in_threadgroup]]) {
    threadgroup uint range[2];
    threadgroup float2 samples[2][256];
    threadgroup bool valid[2][256];
    const uint side = 1u << cooperative_level;
    const uint mask = side * side - 1u;
    const device uint2 *records = sorted_records(records_a, records_b, cooperative_level, cfg.nodes);
    if (lane == 0u) {
        range[0] = lower_bound_cell(records, cfg.nodes, cell, mask);
        range[1] = lower_bound_cell(records, cfg.nodes, cell + 1u, mask);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    uint first = range[0];
    uint last = range[1];
    float2 sum = float2(0.0f);
    uint count = 0u;
    if (last - first < group_size) {
        if (lane == 0u) {
            for (uint i = first; i < last; ++i) {
                uint2 record = records[i];
                if (record.x == invalid_key) continue;
                sum += points[record.y];
                ++count;
            }
        }
    } else {
        // Other lanes can load the next batch while lane zero sums the
        // current one. The following barrier keeps reuse of both buffers safe.
        uint buffer = 0u;
        for (uint start = first; start < last; start += group_size) {
            uint size = min(group_size, last - start);
            if (lane < size) {
                uint2 record = records[start + lane];
                valid[buffer][lane] = record.x != invalid_key;
                if (valid[buffer][lane]) samples[buffer][lane] = points[record.y];
            }
            threadgroup_barrier(mem_flags::mem_threadgroup);
            if (lane == 0u) {
                for (uint i = 0u; i < size; ++i) {
                    if (!valid[buffer][i]) continue;
                    sum += samples[buffer][i];
                    ++count;
                }
            }
            buffer ^= 1u;
        }
    }
    if (lane == 0u) {
        uint key = (side * side - 16u) / 3u + cell;
        store_mass(key, sum, count, keys, masses, cfg, step);
    }
}

static float2 cell_force(uint level, uint x, uint y, float2 point,
                         device atomic_uint *keys, const device float4 *masses,
                         constant Config &cfg, constant Step &step) {
    uint key = cell_key(level, x, y);
    uint stamp = (step.epoch << 27u) | (key + 1u);
    uint slot = hash_slot(key, cfg.table_mask);
    for (;;) {
        uint found = atomic_load_explicit(&keys[slot], memory_order_relaxed);
        if ((found >> 27u) != step.epoch) return float2(0.0f);
        if (found == stamp) {
            float4 mass = masses[slot];
            if (mass.x <= 0.0f || mass.y <= 0.0f || mass.z == 0.0f) return float2(0.0f);
            float2 delta = point - mass.xy;
            float square = delta.x * delta.x + delta.y * delta.y;
            if (square == 0.0f) return float2(0.0f);
            float d = sqrt(square);
            float softened = square < 1.0f ? sqrt(d) : d;
            float scale = ((step.repulsion * mass.z) / softened) / d;
            return delta * scale;
        }
        slot = (slot + 1u) & cfg.table_mask;
    }
}

#if FIELD_FINE_TILE_MASKS
static float2 window_cell_force(uint level, uint x, uint y, uint left, uint top, ulong bits,
                                 float2 point, device atomic_uint *keys,
                                 const device float4 *masses, constant Config &cfg,
                                 constant Step &step) {
    if (bits != ~0ul && ((bits >> ((y - top) * 8u + x - left)) & 1ul) == 0ul)
        return float2(0.0f);
    return cell_force(level, x, y, point, keys, masses, cfg, step);
}
#endif

struct ForceWindow {
    uint left, top, right, bottom;
};

static inline ForceWindow inner_window(ForceWindow outer, uint level, float2 point) {
    const uint left = outer.left, top = outer.top, right = outer.right, bottom = outer.bottom;
    float2 p = point / float(8192u >> level);
    uint inner_left = uint(max(p.x - 1.0f, float(left)));
    uint inner_top = uint(max(p.y - 1.0f, float(top)));
    uint inner_right = right - uint(max(float(right) - p.x - 1.0f, 0.0f));
    uint inner_bottom = bottom - uint(max(float(bottom) - p.y - 1.0f, 0.0f));
    return {inner_left, inner_top, inner_right, inner_bottom};
}

static inline ForceWindow subdivide(ForceWindow window) {
    return {2u * window.left, 2u * window.top, 2u * window.right, 2u * window.bottom};
}

#if FIELD_REPULSION_STENCILS
// Offsets relative to the outer window, packed as row * 8 + column.
// Each row follows the four-strip force accumulation order.
constant uchar interior_stencils[4][27] = {
    { 8,  0,  4, 33,  5, 41, 16,  1, 12, 34, 13, 42, 24,  2,
     20, 35, 21, 43, 32,  3, 28, 36, 29, 44, 40, 37, 45},
    { 8,  0,  5, 34,  9, 42, 16,  1, 13, 35, 17, 43, 24,  2,
     21, 36, 25, 44, 32,  3, 29, 37, 33, 45, 40,  4, 41},
    {16,  0,  4, 41,  8,  5, 24,  1, 12, 42,  9, 13, 32,  2,
     20, 43, 10, 21, 40,  3, 28, 44, 11, 29, 36, 45, 37},
    {16,  0,  5, 42, 17,  8, 24,  1, 13, 43, 25,  9, 32,  2,
     21, 44, 33, 10, 40,  3, 29, 45, 41, 11,  4, 37, 12},
};
#endif

static inline float2 repulse_level(ForceWindow outer, ForceWindow inner, uint level, float2 point,
                                  device atomic_uint *keys, const device float4 *masses,
                                  constant Config &cfg, constant Step &step
#if FIELD_FINE_TILE_MASKS
                                  , device atomic_uint *tiles
#endif
                                  ) {
    const uint left = outer.left, top = outer.top, right = outer.right, bottom = outer.bottom;
    const uint inner_left = inner.left, inner_top = inner.top;
    const uint inner_right = inner.right, inner_bottom = inner.bottom;
#if FIELD_FINE_TILE_MASKS
    ulong bits = ~0ul;
    uint side = 1u << level;
    if (level >= fine_tile_level && left < right && top < bottom &&
        right <= side && bottom <= side && right - left <= 8u && bottom - top <= 8u) {
        bits = fine_window_bits(tiles, level, left, top, right, bottom, step.tile_epoch);
    }
#define WINDOW_FORCE(x, y) window_cell_force(level, x, y, left, top, bits, point, keys, masses, cfg, step)
#else
#define WINDOW_FORCE(x, y) cell_force(level, x, y, point, keys, masses, cfg, step)
#endif
#if FIELD_REPULSION_STENCILS
    uint x = inner_left - left, y = inner_top - top;
    if (right - left == 6u && bottom - top == 6u &&
        inner_right - inner_left == 3u && inner_bottom - inner_top == 3u &&
        x - 1u < 2u && y - 1u < 2u) {
        uint stencil = (x - 1u) + 2u * (y - 1u);
        float2 force = float2(0.0f);
        for (uint i = 0u; i < 27u; ++i) {
            uint offset = interior_stencils[stencil][i];
            force += WINDOW_FORCE(left + (offset & 7u), top + (offset >> 3u));
        }
        return force;
    }
#endif
    uint rows = min(max(bottom - inner_top, inner_bottom - top), 12u);
    uint cols = min(max(inner_right - left, right - inner_left), 12u);
    uint width = min(max(max(inner_left - left, inner_top - top),
                         max(right - inner_right, bottom - inner_bottom)), 4u);
    float2 force = float2(0.0f);
    for (uint k = 0u; k < max(rows, cols); ++k) {
        for (uint j = 0u; j < width; ++j) {
            if (left + j < inner_left && inner_top + k < bottom)
                force += WINDOW_FORCE(left + j, inner_top + k);
            if (left + k < inner_right && top + j < inner_top)
                force += WINDOW_FORCE(left + k, top + j);
            if (inner_right + j < right && top + k < inner_bottom)
                force += WINDOW_FORCE(inner_right + j, top + k);
            if (inner_left + k < right && inner_bottom + j < bottom)
                force += WINDOW_FORCE(inner_left + k, inner_bottom + j);
        }
    }
#undef WINDOW_FORCE
    return force;
}

static inline float2 finish_repulsion(float2 point, float2 noise, float2 result,
                                      device atomic_uint *keys, const device float4 *masses,
                                      constant Config &cfg, constant Step &step) {
    uint2 cell = min(uint2(point), uint2(8191u));
    float2 own = cell_force(last_level, cell.x, cell.y, point, keys, masses, cfg, step);
    result += own + own * noise;
    return advance_point(point, result);
}

#if !FIELD_PARALLEL_REPULSION
kernel void repulse(const device float2 *points [[buffer(CosmosInputPoints)]],
                    device float2 *output [[buffer(CosmosOutputPoints)]],
                    const device float2 *jitter [[buffer(CosmosJitter)]],
                    device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                    const device float4 *masses [[buffer(CosmosCellMasses)]],
                    constant Config &cfg [[buffer(CosmosConfig)]],
                    constant Step &step [[buffer(CosmosStep)]],
#if FIELD_FINE_TILE_MASKS
                    device atomic_uint *tiles [[buffer(CosmosFineTiles)]],
#endif
                    uint i [[thread_position_in_grid]]) {
    if (i >= cfg.nodes) return;
    float2 point = points[i];
    float2 result = float2(0.0f);
    ForceWindow outer = {0u, 0u, 4u, 4u};
    for (uint level = first_level; level <= last_level; ++level) {
        ForceWindow inner = inner_window(outer, level, point);
        if (level != first_level || !omit_coarsest(keys, cfg, step.epoch))
            result += repulse_level(outer, inner, level, point, keys, masses, cfg, step
#if FIELD_FINE_TILE_MASKS
                                             , tiles
#endif
                                             );
        outer = subdivide(inner);
    }
    output[i] = finish_repulsion(point, jitter[i], result, keys, masses, cfg, step);
}
#else
kernel void repulse(const device float2 *points [[buffer(CosmosInputPoints)]],
                    device float2 *levels [[buffer(CosmosLevelForces)]],
                    device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                    const device float4 *masses [[buffer(CosmosCellMasses)]],
                    constant Config &cfg [[buffer(CosmosConfig)]],
                    constant Step &step [[buffer(CosmosStep)]],
#if FIELD_FINE_TILE_MASKS
                    device atomic_uint *tiles [[buffer(CosmosFineTiles)]],
#endif
                    uint2 position [[thread_position_in_grid]]) {
    uint i = position.x;
    if (i >= cfg.nodes) return;
    uint level = first_level + position.y;
    float2 force = float2(0.0f);
    if (level != first_level || !omit_coarsest(keys, cfg, step.epoch)) {
        float2 point = points[i];
        uint2 cell = uint2(point);
        float2 fraction = point - float2(cell);
        const float margin = 1.0f / 1024.0f;
        ForceWindow outer, inner;
        if (level > first_level && point.x >= 2048.5f && point.x <= 6143.5f &&
            point.y >= 2048.5f && point.y <= 6143.5f &&
            fraction.x >= margin && fraction.x <= 1.0f - margin &&
            fraction.y >= margin && fraction.y <= 1.0f - margin) {
            // Away from integer boundaries, doubling the parent's inner
            // window gives the same bounds as the CPU's regular-window path.
            cell = cell >> (last_level - level);
            uint left = (cell.x & ~1u) - 2u, top = (cell.y & ~1u) - 2u;
            outer = {left, top, left + 6u, top + 6u};
            inner = {cell.x - 1u, cell.y - 1u, cell.x + 2u, cell.y + 2u};
        } else {
            outer = {0u, 0u, 4u, 4u};
            for (uint parent = first_level; parent < level; ++parent)
                outer = subdivide(inner_window(outer, parent, point));
            inner = inner_window(outer, level, point);
        }
        force = repulse_level(outer, inner, level, point, keys, masses, cfg, step
#if FIELD_FINE_TILE_MASKS
                                             , tiles
#endif
                                             );
    }
    levels[position.y * cfg.nodes + i] = force;
}

kernel void combine_repulsion(const device float2 *points [[buffer(CosmosInputPoints)]],
                              device float2 *output [[buffer(CosmosOutputPoints)]],
                              const device float2 *jitter [[buffer(CosmosJitter)]],
                              const device float2 *levels [[buffer(CosmosLevelForces)]],
                              device atomic_uint *keys [[buffer(CosmosHashKeys)]],
                              const device float4 *masses [[buffer(CosmosCellMasses)]],
                              constant Config &cfg [[buffer(CosmosConfig)]],
                              constant Step &step [[buffer(CosmosStep)]],
                              uint i [[thread_position_in_grid]]) {
    if (i >= cfg.nodes) return;
    float2 result = float2(0.0f);
    // Keep the original coarse-to-fine addition order.
    for (uint grid = 0u; grid <= last_level - first_level; ++grid)
        result += levels[grid * cfg.nodes + i];
    output[i] = finish_repulsion(points[i], jitter[i], result, keys, masses, cfg, step);
}
#endif

#if FIELD_CHECK_SPRING_QUOTIENT
static inline float checked_spring_quotient(float numerator, float denominator) {
    float reciprocal = fast::divide(1.0f, denominator);
    float estimate = numerator * reciprocal;
    float corrected = fma(fma(-estimate, denominator, numerator), reciprocal, estimate);
    uint magnitude = as_type<uint>(corrected) & 0x7fffffffu;
    uint exponent = magnitude >> 23u;
    if (exponent >= 32u && exponent <= 127u) {
        // Use the smaller adjacent Float32 gap at a power of two. A residual
        // strictly inside this interval certifies round-to-nearest.
        uint half_gap_exponent = exponent - 24u - uint((magnitude & 0x007fffffu) == 0u);
        float half_gap = as_type<float>(half_gap_exponent << 23u);
        float residual = fma(-corrected, denominator, numerator);
        if (fabs(residual) < denominator * half_gap) return corrected;
    }
    return numerator / denominator;
}
#endif

template <bool CheckQuotient>
static inline float2 apply_spring(float2 point, float2 velocity, float2 target,
                                  Link link, float spring) {
    float2 delta = target - (point + velocity);
    float distance = max(sqrt(delta.x * delta.x + delta.y * delta.y), link.rest * 0.99f);
    float numerator = distance - link.rest;
    float ratio;
#if FIELD_CHECK_SPRING_QUOTIENT
    if (CheckQuotient) ratio = checked_spring_quotient(numerator, distance);
    else
#endif
        ratio = numerator / distance;
    float force = ratio * spring * link.strength * link.bias;
    return velocity + delta * force;
}

#if FIELD_GATHER_SPRING_TARGETS
kernel void gather_spring_targets(const device float2 *points [[buffer(CosmosInputPoints)]],
                                   const device uint *offsets [[buffer(CosmosSpringOffsets)]],
                                   const device Link *links [[buffer(CosmosSpringLinks)]],
                                   device float2 *targets [[buffer(CosmosSpringTargets)]],
                                   constant Config &cfg [[buffer(CosmosConfig)]],
                                   constant uint &pass [[buffer(CosmosSpringPass)]],
                                   uint i [[thread_position_in_grid]]) {
    uint first_row = pass * (cfg.nodes + 1u);
    uint first = offsets[first_row];
    if (i < offsets[first_row + cfg.nodes] - first)
        targets[i] = points[links[first + i].target];
}
#endif

kernel void springs(const device float2 *points [[buffer(CosmosInputPoints)]],
                    device float2 *output [[buffer(CosmosOutputPoints)]],
                    const device uint *offsets [[buffer(CosmosSpringOffsets)]],
                    const device Link *links [[buffer(CosmosSpringLinks)]],
                    constant Config &cfg [[buffer(CosmosConfig)]],
                    constant Step &step [[buffer(CosmosStep)]],
                    constant uint &pass [[buffer(CosmosSpringPass)]],
#if FIELD_GROUP_SPRINGS
                    const device uint *order [[buffer(CosmosSpringOrder)]],
#endif
#if FIELD_GATHER_SPRING_TARGETS
                    const device float2 *targets [[buffer(CosmosSpringTargets)]],
#endif
                    uint i [[thread_position_in_grid]]) {
    if (i >= cfg.nodes) return;
#if FIELD_GROUP_SPRINGS
    i = order[pass * cfg.nodes + i];
#endif
    float2 point = points[i];
    float2 velocity = float2(0.0f);
    uint first_row = pass * (cfg.nodes + 1u);
    uint row = first_row + i;
    uint j = offsets[row];
    uint end = offsets[row + 1u];
#if FIELD_GATHER_SPRING_TARGETS
    uint first = offsets[first_row];
#define SPRING_TARGET(index, link) targets[(index) - first]
#else
#define SPRING_TARGET(index, link) points[(link).target]
#endif
#if FIELD_BATCH_SPRING_LOADS
    // The target loads are independent. The velocity updates still run in
    // row order, each starting with the previous link's result.
    if (end - j >= 64u) {
#if FIELD_WIDE_SPRING_BATCHES
        for (; end - j >= 8u; j += 8u) {
            Link a = links[j + 0u], b = links[j + 1u];
            Link c = links[j + 2u], d = links[j + 3u];
            Link e = links[j + 4u], f = links[j + 5u];
            Link g = links[j + 6u], h = links[j + 7u];
            float2 pa = SPRING_TARGET(j + 0u, a), pb = SPRING_TARGET(j + 1u, b);
            float2 pc = SPRING_TARGET(j + 2u, c), pd = SPRING_TARGET(j + 3u, d);
            float2 pe = SPRING_TARGET(j + 4u, e), pf = SPRING_TARGET(j + 5u, f);
            float2 pg = SPRING_TARGET(j + 6u, g), ph = SPRING_TARGET(j + 7u, h);
            velocity = apply_spring<true>(point, velocity, pa, a, step.spring);
            velocity = apply_spring<true>(point, velocity, pb, b, step.spring);
            velocity = apply_spring<true>(point, velocity, pc, c, step.spring);
            velocity = apply_spring<true>(point, velocity, pd, d, step.spring);
            velocity = apply_spring<true>(point, velocity, pe, e, step.spring);
            velocity = apply_spring<true>(point, velocity, pf, f, step.spring);
            velocity = apply_spring<true>(point, velocity, pg, g, step.spring);
            velocity = apply_spring<true>(point, velocity, ph, h, step.spring);
        }
#endif
        for (; end - j >= 4u; j += 4u) {
            Link a = links[j + 0u], b = links[j + 1u];
            Link c = links[j + 2u], d = links[j + 3u];
            float2 pa = SPRING_TARGET(j + 0u, a), pb = SPRING_TARGET(j + 1u, b);
            float2 pc = SPRING_TARGET(j + 2u, c), pd = SPRING_TARGET(j + 3u, d);
            velocity = apply_spring<true>(point, velocity, pa, a, step.spring);
            velocity = apply_spring<true>(point, velocity, pb, b, step.spring);
            velocity = apply_spring<true>(point, velocity, pc, c, step.spring);
            velocity = apply_spring<true>(point, velocity, pd, d, step.spring);
        }
    }
#endif
    for (; j < end; ++j) {
        Link link = links[j];
        velocity = apply_spring<false>(point, velocity, SPRING_TARGET(j, link), link, step.spring);
    }
    output[i] = advance_point(point, velocity);
#undef SPRING_TARGET
}
