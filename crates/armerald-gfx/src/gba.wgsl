// GBA display reconstruction for Armerald's native renderer.
//
// The emulator uploads the raw display state (I/O registers, VRAM, OAM and palette) once per
// frame. The fragment shader reconstructs the layers itself: text/affine backgrounds, sprites,
// priority and the backdrop. It does not consume the software PPU framebuffer.

struct Uniforms {
    words: array<vec4<u32>, 6>,
};

@group(0) @binding(0) var<uniform> regs: Uniforms;
@group(0) @binding(1) var palette_tex: texture_2d<f32>;
@group(0) @binding(2) var vram_tex: texture_2d<f32>;
@group(0) @binding(3) var<storage, read> oam: array<u32>;

const WIDTH: i32 = 240;
const HEIGHT: i32 = 160;

fn word(index: u32) -> u32 {
    return regs.words[index / 4u][index % 4u];
}

fn read8(offset: u32) -> u32 {
    return (word(offset / 4u) >> ((offset % 4u) * 8u)) & 0xFFu;
}

fn read16(offset: u32) -> u32 {
    return read8(offset) | (read8(offset + 1u) << 8u);
}

fn s16(value: u32) -> i32 {
    return select(i32(value), i32(value) - 65536, (value & 0x8000u) != 0u);
}

fn vram8(address: u32) -> u32 {
    let x = i32(address & 255u);
    let y = i32(address >> 8u);
    return u32(textureLoad(vram_tex, vec2<i32>(x, y), 0).r * 255.0 + 0.5);
}

fn vram16(address: u32) -> u32 {
    return vram8(address) | (vram8(address + 1u) << 8u);
}

fn palette_color(index: u32, object: bool) -> vec4<f32> {
    let row = select(0, 1, object);
    return textureLoad(palette_tex, vec2<i32>(i32(index & 255u), row), 0);
}

fn bgr555(value: u32) -> vec4<f32> {
    let r = f32(value & 31u) * 8.0 / 255.0;
    let g = f32((value >> 5u) & 31u) * 8.0 / 255.0;
    let b = f32((value >> 10u) & 31u) * 8.0 / 255.0;
    return vec4<f32>(r, g, b, 1.0);
}

fn channel5(value: f32) -> u32 {
    return u32(value * 255.0 / 8.0 + 0.5);
}

fn blend5(top: vec4<f32>, bottom: vec4<f32>, eva: u32, evb: u32) -> vec4<f32> {
    let a = vec3<u32>(channel5(top.r), channel5(top.g), channel5(top.b));
    let b = vec3<u32>(channel5(bottom.r), channel5(bottom.g), channel5(bottom.b));
    let mixed = (a * eva + b * evb) >> vec3<u32>(4u);
    let clamped = min(mixed, vec3<u32>(31u));
    return vec4<f32>(
        f32(clamped.x) * 8.0 / 255.0,
        f32(clamped.y) * 8.0 / 255.0,
        f32(clamped.z) * 8.0 / 255.0,
        1.0,
    );
}

struct Sample {
    color: vec4<f32>,
    priority: u32,
    rank: u32,
    valid: bool,
    semi: bool,
}

fn invalid_sample() -> Sample {
    return Sample(vec4<f32>(0.0), 9u, 9u, false, false);
}

fn text_bg(index: u32, pixel: vec2<i32>) -> Sample {
    let cnt = read16(0x08u + index * 2u);
    let size_bits = (cnt >> 14u) & 3u;
    let size = 256u << size_bits;
    if size > 256u {
        return invalid_sample();
    }
    let map_base = ((cnt >> 8u) & 0x1Fu) * 0x800u;
    let char_base = ((cnt >> 2u) & 3u) * 0x4000u;
    let colors256 = (cnt & 0x0080u) != 0u;
    let tile_x = (u32(pixel.x) + read16(0x10u + index * 4u)) & (size - 1u);
    let tile_y = (u32(pixel.y) + read16(0x12u + index * 4u)) & (size - 1u);
    let tiles_per_row = size / 8u;
    let map_offset = ((tile_y / 8u) * tiles_per_row + tile_x / 8u) * 2u;
    let entry = vram16(map_base + map_offset);
    var tx = tile_x % 8u;
    var ty = tile_y % 8u;
    if (entry & 0x0400u) != 0u {
        tx = 7u - tx;
    }
    if (entry & 0x0800u) != 0u {
        ty = 7u - ty;
    }
    let tile = entry & 0x03FFu;
    var palette_index = 0u;
    if colors256 {
        let address = char_base + tile * 64u + ty * 8u + tx;
        let color = vram8(address);
        if color == 0u {
            return invalid_sample();
        }
        palette_index = color;
    } else {
        let address = char_base + tile * 32u + ty * 4u + tx / 2u;
        let packed = vram8(address);
        let color = select(packed & 0x0Fu, packed >> 4u, (tx & 1u) != 0u);
        if color == 0u {
            return invalid_sample();
        }
        palette_index = ((entry >> 12u) & 0x0Fu) * 16u + color;
    }
    return Sample(palette_color(palette_index, false), cnt & 3u, index + 1u, true, false);
}

fn affine_bg(index: u32, pixel: vec2<i32>) -> Sample {
    let cnt = read16(0x08u + index * 2u);
    let size_bits = (cnt >> 14u) & 3u;
    let size = 128u << size_bits;
    if size > 256u {
        return invalid_sample();
    }
    let map_base = ((cnt >> 8u) & 0x1Fu) * 0x800u;
    let char_base = ((cnt >> 2u) & 3u) * 0x4000u;
    let base = (index - 2u) * 16u;
    let pa = s16(read16(0x20u + base));
    let pb = s16(read16(0x22u + base));
    let pc = s16(read16(0x24u + base));
    let pd = s16(read16(0x26u + base));
    let low_x = read16(0x28u + base);
    let high_x = read16(0x2Au + base) & 0x0FFFu;
    let low_y = read16(0x2Cu + base);
    let high_y = read16(0x2Eu + base) & 0x0FFFu;
    let raw_x = (high_x << 16u) | low_x;
    let raw_y = (high_y << 16u) | low_y;
    let sign_x = select(0u, 0xF0000000u, (high_x & 0x0800u) != 0u);
    let sign_y = select(0u, 0xF0000000u, (high_y & 0x0800u) != 0u);
    let ref_x = bitcast<i32>(raw_x | sign_x);
    let ref_y = bitcast<i32>(raw_y | sign_y);
    let tex_x = ref_x + pa * pixel.x + pb * pixel.y;
    let tex_y = ref_y + pc * pixel.x + pd * pixel.y;
    var tx = tex_x >> 8;
    var ty = tex_y >> 8;
    let wrap = (cnt & 0x2000u) != 0u;
    let size_i = i32(size);
    if wrap {
        tx = ((tx % size_i) + size_i) % size_i;
        ty = ((ty % size_i) + size_i) % size_i;
    } else if tx < 0 || ty < 0 || tx >= size_i || ty >= size_i {
        return invalid_sample();
    }
    let tiles_per_row = size / 8u;
    let map_offset = (u32(ty) / 8u) * tiles_per_row + u32(tx) / 8u;
    let tile = vram8(map_base + map_offset);
    let address = char_base + tile * 64u + (u32(ty) % 8u) * 8u + (u32(tx) % 8u);
    let color = vram8(address);
    if color == 0u {
        return invalid_sample();
    }
    return Sample(palette_color(color, false), cnt & 3u, index + 1u, true, false);
}

fn bg_sample(index: u32, pixel: vec2<i32>) -> Sample {
    let dispcnt = read16(0u);
    if (dispcnt & (0x0100u << index)) == 0u {
        return invalid_sample();
    }
    let mode = dispcnt & 7u;
    let affine = (mode == 1u && index == 2u) || (mode == 2u && index >= 2u);
    if affine {
        return affine_bg(index, pixel);
    }
    return text_bg(index, pixel);
}

fn sprite_dimensions(shape: u32, size: u32) -> vec2<u32> {
    if shape == 0u {
        return vec2<u32>(8u << size, 8u << size);
    }
    if shape == 1u {
        let horizontal = array<vec2<u32>, 4>(
            vec2<u32>(16u, 8u),
            vec2<u32>(32u, 8u),
            vec2<u32>(32u, 16u),
            vec2<u32>(64u, 32u),
        );
        return horizontal[size];
    }
    let vertical = array<vec2<u32>, 4>(
        vec2<u32>(8u, 16u),
        vec2<u32>(8u, 32u),
        vec2<u32>(16u, 32u),
        vec2<u32>(32u, 64u),
    );
    return vertical[size];
}

fn obj_sample(pixel: vec2<i32>) -> Sample {
    let dispcnt = read16(0u);
    let one_dimensional = (dispcnt & 0x0040u) != 0u;
    var best = invalid_sample();
    for (var i = 0u; i < 128u; i = i + 1u) {
        let packed = oam[i * 2u];
        let a0 = packed & 0xFFFFu;
        let a1 = packed >> 16u;
        let a2 = oam[i * 2u + 1u] & 0xFFFFu;
        let rot_scale = (a0 & 0x0100u) != 0u;
        let disabled = !rot_scale && (a0 & 0x0200u) != 0u;
        let object_mode = (a0 >> 10u) & 3u;
        if disabled || object_mode == 3u || object_mode == 2u {
            continue;
        }
        // Affine sprites are handled by the software fallback for now.
        if rot_scale {
            continue;
        }
        let shape = (a0 >> 14u) & 3u;
        let size = (a1 >> 14u) & 3u;
        if shape == 3u {
            continue;
        }
        let dimensions = sprite_dimensions(shape, size);
        let x0 = i32(a1 & 0x01FFu);
        let y0 = i32(a0 & 0x00FFu);
        let sx = select(x0, x0 - 512, x0 >= 256);
        var dx = pixel.x - sx;
        var dy = pixel.y - y0;
        if dy < 0 {
            dy = 256 + dy;
        }
        if dx < 0 || dy < 0 || dx >= i32(dimensions.x) || dy >= i32(dimensions.y) {
            continue;
        }
        if (a1 & 0x1000u) != 0u {
            dx = i32(dimensions.x) - 1 - dx;
        }
        if (a1 & 0x2000u) != 0u {
            dy = i32(dimensions.y) - 1 - dy;
        }
        let colors256 = (a0 & 0x2000u) != 0u;
        let tile_base = a2 & 0x03FFu;
        let tile_units = select(1u, 2u, colors256);
        var tile = 0u;
        if one_dimensional {
            tile = tile_base + (u32(dy) / 8u * (dimensions.x / 8u) + u32(dx) / 8u) * tile_units;
        } else {
            tile = tile_base + (u32(dy) / 8u) * 0x20u + u32(dx) / 8u;
        }
        let address = 0x10000u + tile * 32u;
        var palette_index = 0u;
        if colors256 {
            let color = vram8(address + (u32(dy) % 8u) * 8u + u32(dx) % 8u);
            if color == 0u {
                continue;
            }
            palette_index = color;
        } else {
            let address2 = address + (u32(dy) % 8u) * 4u + (u32(dx) % 8u) / 2u;
            let packed_color = vram8(address2);
            let color = select(packed_color & 0x0Fu, packed_color >> 4u, (u32(dx) & 1u) != 0u);
            if color == 0u {
                continue;
            }
            palette_index = ((a2 >> 12u) & 0x0Fu) * 16u + color;
        }
        let priority = (a2 >> 10u) & 3u;
        if !best.valid || priority < best.priority {
            best = Sample(
                palette_color(palette_index, true),
                priority,
                0u,
                true,
                object_mode == 1u,
            );
        }
    }
    return best;
}

fn consider(candidate: Sample, top: ptr<function, Sample>, second: ptr<function, Sample>) {
    if !candidate.valid {
        return;
    }
    let ahead = candidate.priority < (*top).priority
        || (candidate.priority == (*top).priority && candidate.rank < (*top).rank);
    if ahead {
        *second = *top;
        *top = candidate;
    } else if !(*second).valid
        || candidate.priority < (*second).priority
        || (candidate.priority == (*second).priority && candidate.rank < (*second).rank)
    {
        *second = candidate;
    }
}

fn bldcnt_bit(rank: u32) -> u32 {
    if rank == 0u {
        return 1u << 4u; // OBJ
    }
    if rank >= 1u && rank <= 4u {
        return 1u << (rank - 1u); // BG0..BG3
    }
    return 1u << 5u; // backdrop
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    return vec4<f32>(positions[index], 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let pixel = vec2<i32>(i32(position.x), i32(position.y));
    let dispcnt = read16(0u);
    if (dispcnt & 0x0080u) != 0u {
        return vec4<f32>(1.0);
    }
    let mode = dispcnt & 7u;
    if mode > 2u {
        return vec4<f32>(0.0);
    }
    var top = Sample(vec4<f32>(0.0, 0.0, 0.0, 1.0), 4u, 9u, true, false);
    top.color = textureLoad(palette_tex, vec2<i32>(0, 0), 0);
    var second = invalid_sample();
    for (var layer = 0u; layer < 4u; layer = layer + 1u) {
        consider(bg_sample(layer, pixel), &top, &second);
    }
    consider(obj_sample(pixel), &top, &second);
    var color = top.color;
    if top.semi {
        let alpha = read16(0x52u);
        let eva = min(alpha & 0x1Fu, 16u);
        let evb = min((alpha >> 8u) & 0x1Fu, 16u);
        let under = select(vec4<f32>(0.0, 0.0, 0.0, 1.0), second.color, second.valid);
        color = blend5(top.color, under, eva, evb);
    }
    let bldcnt = read16(0x50u);
    let effect = (bldcnt >> 6u) & 3u;
    if effect == 1u {
        let alpha = read16(0x52u);
        let eva = min(alpha & 0x1Fu, 16u);
        let evb = min((alpha >> 8u) & 0x1Fu, 16u);
        let first_targets = bldcnt & 0x3Fu;
        let second_targets = (bldcnt >> 8u) & 0x3Fu;
        var under = second.color;
        var under_valid = second.valid;
        if !under_valid && (second_targets & (1u << 5u)) != 0u {
            under = textureLoad(palette_tex, vec2<i32>(0, 0), 0);
            under_valid = true;
        }
        if under_valid
            && (first_targets & bldcnt_bit(top.rank)) != 0u
            && (second_targets & bldcnt_bit(second.rank)) != 0u
        {
            color = blend5(top.color, under, eva, evb);
        }
    }
    return color;
}

