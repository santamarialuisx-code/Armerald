//! The GBA picture processing unit: registers, scanline timing and the software renderer.
//!
//! The PPU is rendered one scanline at a time, when the hardware finishes the visible part of
//! that line (cycle 1006, the start of HBlank). Rendering per line rather than per frame is what
//! makes register changes made in HBlank/VCount handlers visible on the next line, which is how
//! the cartridge's effects are written; it also means the framebuffer is complete, and frozen,
//! when the VBlank interrupt fires.
//!
//! Everything the renderer reads lives in memory the bus owns (`palette`, `vram`, `oam`) and in
//! the I/O register block; this module holds only PPU-private state (the framebuffer, the
//! internal affine reference points and the frame counter). That keeps the memory map in one
//! place: there is exactly one copy of VRAM, one of palette RAM and one of OAM.
//!
//! Supported: modes 0–5, text and affine backgrounds, bitmap modes 3/4/5, OBJ normal/affine/
//! semi-transparent sprites with 16- and 256-colour tiles, the three window regions,
//! alpha/brightness blending, screen-anchored mosaic and forced blank. Not modelled: the exact
//! per-dot fetch pipeline, sprite rendering budgets, and the mid-frame semantics of writes to
//! the affine reference registers (the documented per-line formula is used instead).

/// Native framebuffer width in pixels.
pub const SCREEN_WIDTH: usize = 240;
/// Native framebuffer height in pixels.
pub const SCREEN_HEIGHT: usize = 160;
/// Pixels in one frame.
pub const FRAME_PIXELS: usize = SCREEN_WIDTH * SCREEN_HEIGHT;

/// CPU cycles in one scanline.
pub const CYCLES_PER_LINE: u64 = 1232;
/// Scanlines in one frame, visible plus vertical blank.
pub const LINES_PER_FRAME: u64 = 228;
/// Scanlines actually displayed.
pub const VISIBLE_LINES: u64 = 160;
/// Cycle within a scanline where the visible part ends and HBlank begins.
pub const HBLANK_START_CYCLE: u64 = 1006;

/// A 15-bit BGR555 colour, the format palette RAM and the framebuffer use.
pub type Color = u16;

/// The colour forced blank displays.
pub const FORCED_BLANK_COLOR: Color = 0x7FFF;

/// Palette entries in palette RAM: 256 background + 256 object colours.
pub const PALETTE_ENTRIES: usize = 512;

/// What a frame observer wants the machine to do after seeing a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameControl {
    /// Keep running.
    Continue,
    /// Stop the machine after this frame.
    Stop,
}

/// Display state captured when a frame completes, for a native renderer.
///
/// Unlike [`Frame::pixels`], this is the inputs of the GBA display: the renderer decides how
/// to turn tilemaps, sprites and effects into pixels. The slices borrow the emulator's memory
/// for the duration of the observer call.
#[derive(Debug, Clone, Copy)]
pub struct DisplayFrame<'a> {
    /// `DISPCNT`.
    pub dispcnt: u16,
    /// `BG0CNT`..`BG3CNT`.
    pub bgcnt: [u16; 4],
    /// `BG0HOFS`..`BG3VOFS`, in pixels.
    pub bg_offset: [[u16; 2]; 4],
    /// Affine parameters for BG2 and BG3: `PA`, `PB`, `PC`, `PD`.
    pub bg_affine: [[i16; 4]; 2],
    /// Affine reference points for BG2 and BG3, in 19.8 fixed point.
    pub bg_reference: [[i32; 2]; 2],
    /// `BLDCNT`.
    pub bldcnt: u16,
    /// `BLDALPHA`.
    pub bldalpha: u16,
    /// `BLDY`.
    pub bldy: u16,
    /// `MOSAIC`.
    pub mosaic: u16,
    /// `WIN0H`, `WIN1H`, `WIN0V`, `WIN1V`.
    pub window_ranges: [u16; 4],
    /// `WININ`.
    pub winin: u16,
    /// `WINOUT`.
    pub winout: u16,
    /// Raw I/O register bytes (`0x04000000..`), for backends that decode registers themselves.
    pub io: &'a [u8],
    /// Palette RAM, two bytes per entry.
    pub palette: &'a [u8],
    /// VRAM, including the object character area.
    pub vram: &'a [u8],
    /// OAM.
    pub oam: &'a [u8],
    /// The software PPU's result for this frame, used as the reference until a native
    /// backend can reproduce every effect.
    pub reference: &'a [Color],
}

/// One completed frame, borrowed from the PPU that produced it.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    /// Frame index, starting at 1 for the first frame the PPU finishes.
    pub index: u64,
    /// Always [`SCREEN_WIDTH`].
    pub width: usize,
    /// Always [`SCREEN_HEIGHT`].
    pub height: usize,
    /// One BGR555 colour per pixel, top-left first.
    pub pixels: &'a [Color],
    /// Display inputs for the native renderer.
    pub display: DisplayFrame<'a>,
}

/// One of the six things the compositor can draw at a pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layer {
    Backdrop,
    Bg0,
    Bg1,
    Bg2,
    Bg3,
    Obj,
}

impl Layer {
    /// Ordering rank at equal priority: sprites in front, then BG0…BG3, backdrop last.
    const fn rank(self) -> u16 {
        match self {
            Self::Obj => 0,
            Self::Bg0 => 1,
            Self::Bg1 => 2,
            Self::Bg2 => 3,
            Self::Bg3 => 4,
            Self::Backdrop => 5,
        }
    }

    /// `BLDCNT` target bit for this layer.
    const fn target_bit(self) -> u16 {
        match self {
            Self::Bg0 => 1 << 0,
            Self::Bg1 => 1 << 1,
            Self::Bg2 => 1 << 2,
            Self::Bg3 => 1 << 3,
            Self::Obj => 1 << 4,
            Self::Backdrop => 1 << 5,
        }
    }
}

/// A layer's contribution at one pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Candidate {
    color: Color,
    priority: u8,
    layer: Layer,
    /// A sprite in semi-transparent mode (attr0 mode 1): always alpha-blended.
    semi_transparent: bool,
}

impl Candidate {
    /// Priority key: lower wins; at equal priority sprites beat BG0, BG0 beats BG1, and so on.
    const fn key(self) -> u16 {
        (self.priority as u16) << 4 | self.layer.rank()
    }
}

/// A sprite pixel that won its priority slot at one x coordinate of the current scanline.
#[derive(Debug, Clone, Copy, Default)]
struct SpritePixel {
    color: Color,
    priority: u8,
    /// Whether any sprite covers the pixel (for the OBJ window), independent of priority.
    covered: bool,
    present: bool,
    semi_transparent: bool,
}

/// Static description of one of the four tile backgrounds.
#[derive(Debug, Clone, Copy)]
struct Background {
    layer: Layer,
    /// Offset of `BGxCNT` in the I/O block.
    cnt_offset: usize,
    /// Offset of `BGxHOFS` in the I/O block.
    hofs_offset: usize,
}

impl Background {
    /// The four backgrounds, with their register offsets.
    const ALL: [Self; 4] = [
        Self {
            layer: Layer::Bg0,
            cnt_offset: 0x08,
            hofs_offset: 0x10,
        },
        Self {
            layer: Layer::Bg1,
            cnt_offset: 0x0A,
            hofs_offset: 0x14,
        },
        Self {
            layer: Layer::Bg2,
            cnt_offset: 0x0C,
            hofs_offset: 0x18,
        },
        Self {
            layer: Layer::Bg3,
            cnt_offset: 0x0E,
            hofs_offset: 0x1C,
        },
    ];
}

/// The PPU-private state: framebuffer, frame counter and the affine reference points.
#[derive(Debug)]
pub struct Ppu {
    framebuffer: Box<[Color; FRAME_PIXELS]>,
    frame_index: u64,
    /// Internal 28-bit reference points for BG2 and BG3, `(x, y)` in 19.8 fixed point.
    affine_refs: [[i32; 2]; 2],
    /// Scanline last rendered in this frame, to make repeated calls idempotent.
    rendered_line: Option<u32>,
}

impl Default for Ppu {
    fn default() -> Self {
        Self::new()
    }
}

impl Ppu {
    /// Creates a PPU with a blank framebuffer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            framebuffer: Box::new([0; FRAME_PIXELS]),
            frame_index: 0,
            affine_refs: [[0; 2]; 2],
            rendered_line: None,
        }
    }

    /// The current framebuffer, one BGR555 colour per pixel, top-left first.
    #[must_use]
    pub fn framebuffer(&self) -> &[Color] {
        &self.framebuffer[..]
    }

    /// How many complete frames the PPU has finished.
    #[must_use]
    pub const fn frame_index(&self) -> u64 {
        self.frame_index
    }

    /// The 28-bit internal reference point of an affine background (`0` = BG2, `1` = BG3).
    #[must_use]
    pub const fn affine_reference(&self, background: usize) -> [i32; 2] {
        self.affine_refs[background]
    }

    /// Applies a write to the low or high half of `BGxX`/`BGxY`.
    ///
    /// The internal reference is 28 bits wide, stored in 19.8 fixed point. Writing the low half
    /// replaces bits 0–15 and writing the high half replaces bits 16–27, sign-extending from
    /// bit 27 as the hardware does. Every write updates the value the current line uses.
    pub fn write_affine_reference(
        &mut self,
        background: usize,
        axis: usize,
        high: bool,
        value: u16,
    ) {
        let reference = &mut self.affine_refs[background][axis];
        if high {
            let high_bits = u32::from(value & 0x0FFF) << 16;
            let signed = if high_bits & 0x0800_0000 != 0 {
                (high_bits | 0xF000_0000) as i32
            } else {
                high_bits as i32
            };
            *reference = (*reference & 0x0000_FFFF) | signed;
        } else {
            *reference = (*reference & !0xFFFF) | i32::from(value);
        }
    }

    /// Reads the 16 bits the game would see when reading `BGxX_L/H` or `BGxY_L/H`.
    #[must_use]
    pub fn read_affine_reference(&self, background: usize, axis: usize, high: bool) -> u16 {
        let value = self.affine_refs[background][axis];
        if high {
            ((value as u32) >> 16) as u16 & 0x0FFF
        } else {
            value as u16
        }
    }

    /// Called when the PPU enters VBlank: closes the current frame.
    pub fn begin_vblank(&mut self) {
        self.frame_index += 1;
        self.rendered_line = None;
    }

    /// Renders one visible scanline into the framebuffer.
    ///
    /// `line` is the VCOUNT value (0–159). Memory slices are the bus's palette, VRAM and OAM;
    /// `io` is the 1 KiB I/O block.
    pub fn render_scanline(
        &mut self,
        line: u32,
        io: &[u8],
        palette: &[u8],
        vram: &[u8],
        oam: &[u8],
    ) {
        if line >= VISIBLE_LINES as u32 || self.rendered_line == Some(line) {
            return;
        }
        self.rendered_line = Some(line);
        let dispcnt = read_u16(io, 0x00);
        let row = line as usize * SCREEN_WIDTH;
        let backdrop = palette_color(palette, 0);
        if dispcnt & 0x0080 != 0 {
            self.framebuffer[row..row + SCREEN_WIDTH].fill(FORCED_BLANK_COLOR);
            return;
        }
        let mode = (dispcnt & 0x0007) as u8;
        if mode > 5 {
            self.framebuffer[row..row + SCREEN_WIDTH].fill(backdrop);
            return;
        }

        // Sprites are gathered first: the OBJ window needs to know which pixels they cover,
        // and the compositor needs their colours and priorities.
        let mut sprite_pixels = [SpritePixel::default(); SCREEN_WIDTH];
        let obj_enabled = dispcnt & 0x1000 != 0;
        let obj_window = dispcnt & 0x8000 != 0;
        if obj_enabled || obj_window {
            self.render_sprites(line, io, palette, vram, oam, &mut sprite_pixels);
        }

        let window = WindowMasks::new(line, dispcnt, io, &sprite_pixels);
        for x in 0..SCREEN_WIDTH {
            let (enabled_layers, effects_enabled) = window.pixel(x);
            let mut candidates = [Candidate {
                color: backdrop,
                priority: 4,
                layer: Layer::Backdrop,
                semi_transparent: false,
            }; 6];
            let mut count = 1; // the backdrop is always there, behind everything

            for (index, background) in Background::ALL.iter().enumerate() {
                let window_bit = 1u8 << index;
                let dispcnt_bit = 1 << (8 + index);
                if enabled_layers & window_bit == 0 || dispcnt & dispcnt_bit == 0 {
                    continue;
                }
                if !bg_present(mode, index) {
                    continue;
                }
                let color = if mode >= 3 && index == 2 {
                    bitmap_pixel(
                        self.affine_refs[0],
                        mode,
                        dispcnt,
                        x,
                        line as usize,
                        io,
                        palette,
                        vram,
                    )
                } else if is_affine(mode, index) {
                    self.affine_pixel(index, x, line as usize, io, palette, vram)
                } else {
                    text_pixel(index, x, line as usize, io, palette, vram)
                };
                if let Some(color) = color {
                    let priority = (read_u16(io, background.cnt_offset) & 3) as u8;
                    candidates[count] = Candidate {
                        color,
                        priority,
                        layer: background.layer,
                        semi_transparent: false,
                    };
                    count += 1;
                }
            }

            let sprite = sprite_pixels[x];
            if sprite.present && obj_enabled && enabled_layers & 0x10 != 0 {
                candidates[count] = Candidate {
                    color: sprite.color,
                    priority: sprite.priority,
                    layer: Layer::Obj,
                    semi_transparent: sprite.semi_transparent,
                };
                count += 1;
            }

            let top = pick_top(&candidates[..count]).unwrap_or(candidates[0]);
            let second = pick_second(&candidates[..count], top);
            self.framebuffer[row + x] = composite(top, second, io, effects_enabled);
        }
    }

    /// Fetches one affine background pixel.
    fn affine_pixel(
        &self,
        index: usize,
        x: usize,
        y: usize,
        io: &[u8],
        palette: &[u8],
        vram: &[u8],
    ) -> Option<Color> {
        let background = Background::ALL[index];
        let cnt = read_u16(io, background.cnt_offset);
        let char_base = usize::from((cnt >> 2) & 3) * 0x4000;
        let map_base = usize::from((cnt >> 8) & 0x1F) * 0x800;
        let wrap = cnt & 0x2000 != 0;
        let mosaic_enabled = cnt & 0x0040 != 0;
        let (mut sample_x, mut sample_y) = (x, y);
        if mosaic_enabled {
            let (mosaic_h, mosaic_v) = mosaic_sizes(io);
            sample_x -= sample_x % mosaic_h;
            sample_y -= sample_y % mosaic_v;
        }
        let size_pixels = match (cnt >> 14) & 3 {
            0 => 128usize,
            1 => 256,
            2 => 512,
            _ => 1024,
        };
        let reference = self.affine_refs[index - 2];
        let base = (index - 2) * 0x10;
        let pa = i32::from(read_i16(io, 0x20 + base));
        let pb = i32::from(read_i16(io, 0x20 + base + 2));
        let pc = i32::from(read_i16(io, 0x20 + base + 4));
        let pd = i32::from(read_i16(io, 0x20 + base + 6));
        let xs = sample_x as i32;
        let ys = sample_y as i32;
        let tex_x = reference[0]
            .wrapping_add(pa.wrapping_mul(xs))
            .wrapping_add(pb.wrapping_mul(ys));
        let tex_y = reference[1]
            .wrapping_add(pc.wrapping_mul(xs))
            .wrapping_add(pd.wrapping_mul(ys));
        let mut tx = tex_x >> 8;
        let mut ty = tex_y >> 8;
        let size_i32 = size_pixels as i32;
        if wrap {
            tx = tx.rem_euclid(size_i32);
            ty = ty.rem_euclid(size_i32);
        } else if tx < 0 || ty < 0 || tx >= size_i32 || ty >= size_i32 {
            return None;
        }
        let tx = tx as usize;
        let ty = ty as usize;
        // Affine backgrounds use one byte per tile in a linear, row-major map; they do not
        // use the 8x8 entry blocks of text backgrounds.
        let map_width_tiles = size_pixels / 8;
        let map_offset = (ty / 8) * map_width_tiles + (tx / 8);
        let tile = *vram.get(map_base + map_offset)? as usize;
        let offset = char_base + tile * 64 + (ty % 8) * 8 + (tx % 8);
        let color_index = *vram.get(offset)? as usize;
        if color_index == 0 {
            return None;
        }
        Some(palette_color(palette, color_index))
    }

    /// Renders the sprite layer of one scanline.
    fn render_sprites(
        &self,
        line: u32,
        io: &[u8],
        palette: &[u8],
        vram: &[u8],
        oam: &[u8],
        out: &mut [SpritePixel; SCREEN_WIDTH],
    ) {
        let dispcnt = read_u16(io, 0x00);
        let mode = (dispcnt & 0x0007) as u8;
        let one_dimensional = dispcnt & 0x0040 != 0 || mode >= 3;
        let obj_char_base = if mode >= 3 { 0x1_4000 } else { 0x1_0000 };
        let (mosaic_h, mosaic_v) = obj_mosaic_sizes(io);
        let y = line as i32;
        for index in 0..128usize {
            let base = index * 8;
            let attr0 = read_u16(oam, base);
            let attr1 = read_u16(oam, base + 2);
            let attr2 = read_u16(oam, base + 4);
            let rot_scale = attr0 & 0x0100 != 0;
            let double_size = rot_scale && attr0 & 0x0200 != 0;
            let disabled = !rot_scale && attr0 & 0x0200 != 0;
            let obj_mode = (attr0 >> 10) & 3;
            if obj_mode == 3 || disabled {
                continue;
            }
            let shape = (attr0 >> 14) & 3;
            let size = (attr1 >> 14) & 3;
            let Some((texture_width, texture_height)) = sprite_dimensions(shape, size) else {
                continue;
            };
            let box_width = if double_size {
                texture_width * 2
            } else {
                texture_width
            };
            let box_height = if double_size {
                texture_height * 2
            } else {
                texture_height
            };
            let mut x = i32::from(attr1 & 0x01FF);
            if x >= 256 {
                x -= 512;
            }
            let object_y = i32::from(attr0 & 0x00FF);
            if wrapped_row(y, object_y, box_height).is_none() {
                continue;
            }
            let left = x;
            if left >= SCREEN_WIDTH as i32 || left + box_width <= 0 {
                continue;
            }
            let colors256 = attr0 & 0x2000 != 0;
            let tile_base = usize::from(attr2 & 0x03FF);
            let palette_bank = usize::from(attr2 >> 12);
            let priority = ((attr2 >> 10) & 3) as u8;
            let obj_mosaic = attr0 & 0x1000 != 0;
            let hflip = !rot_scale && attr1 & 0x1000 != 0;
            let vflip = !rot_scale && attr1 & 0x2000 != 0;
            let affine_index = usize::from((attr1 >> 9) & 0x1F);
            let (pa, pb, pc, pd) = if rot_scale {
                let param = 6 + affine_index * 0x20;
                (
                    i32::from(read_i16(oam, param)),
                    i32::from(read_i16(oam, param + 8)),
                    i32::from(read_i16(oam, param + 16)),
                    i32::from(read_i16(oam, param + 24)),
                )
            } else {
                (0, 0, 0, 0)
            };
            let start = left.max(0) as usize;
            let end = (left + box_width).min(SCREEN_WIDTH as i32) as usize;
            for (px, slot) in out.iter_mut().enumerate().take(end).skip(start) {
                let screen_x = px as i32;
                let sample_x = if obj_mosaic {
                    screen_x - screen_x.rem_euclid(mosaic_h as i32)
                } else {
                    screen_x
                };
                let sample_y = if obj_mosaic {
                    y - y.rem_euclid(mosaic_v as i32)
                } else {
                    y
                };
                let Some(sample_row) = wrapped_row(sample_y, object_y, box_height) else {
                    continue;
                };
                let (tex_x, tex_y) = if rot_scale {
                    let dx = sample_x - (left + box_width / 2);
                    let dy = sample_row as i32 - box_height / 2;
                    (
                        ((pa.wrapping_mul(dx).wrapping_add(pb.wrapping_mul(dy))) >> 8)
                            + texture_width / 2,
                        ((pc.wrapping_mul(dx).wrapping_add(pd.wrapping_mul(dy))) >> 8)
                            + texture_height / 2,
                    )
                } else {
                    let mut tx = sample_x - left;
                    let mut ty = sample_row as i32;
                    if hflip {
                        tx = texture_width - 1 - tx;
                    }
                    if vflip {
                        ty = texture_height - 1 - ty;
                    }
                    (tx, ty)
                };
                if tex_x < 0 || tex_y < 0 || tex_x >= texture_width || tex_y >= texture_height {
                    continue;
                }
                let color = sprite_color(
                    one_dimensional,
                    colors256,
                    tile_base,
                    palette_bank,
                    tex_x as usize,
                    tex_y as usize,
                    texture_width as usize,
                    obj_char_base,
                    vram,
                    palette,
                );
                if obj_mode == 2 {
                    // OBJ window: the sprite is not drawn, it only masks the window.
                    if color.is_some() {
                        slot.covered = true;
                    }
                    continue;
                }
                let Some(color) = color else {
                    continue;
                };
                if !slot.present || priority < slot.priority {
                    *slot = SpritePixel {
                        color,
                        priority,
                        covered: true,
                        present: true,
                        semi_transparent: obj_mode == 1,
                    };
                } else {
                    slot.covered = true;
                }
            }
        }
    }
}

/// The row of a sprite's box that a screen line shows, honouring the 8-bit Y wrap.
const fn wrapped_row(y: i32, object_y: i32, height: i32) -> Option<usize> {
    let relative = if y >= object_y {
        y - object_y
    } else {
        y + 256 - object_y
    };
    if relative >= 0 && relative < height {
        Some(relative as usize)
    } else {
        None
    }
}

/// Background mosaic sizes (block size in pixels).
fn mosaic_sizes(io: &[u8]) -> (usize, usize) {
    let mosaic = read_u16(io, 0x4C);
    (
        usize::from(mosaic & 0x0F) + 1,
        usize::from((mosaic >> 4) & 0x0F) + 1,
    )
}

/// Object mosaic sizes (block size in pixels).
fn obj_mosaic_sizes(io: &[u8]) -> (usize, usize) {
    let mosaic = read_u16(io, 0x4C);
    (
        usize::from((mosaic >> 8) & 0x0F) + 1,
        usize::from((mosaic >> 12) & 0x0F) + 1,
    )
}

/// Whether the mode's `index`-th background is affine.
const fn is_affine(mode: u8, index: usize) -> bool {
    matches!((mode, index), (1, 2) | (2, 2) | (2, 3))
}

/// Whether the mode uses the given background index as a tile/bitmap layer.
const fn bg_present(mode: u8, index: usize) -> bool {
    match mode {
        0 => true,
        1 => index <= 2,
        2 => index >= 2,
        3..=5 => index == 2,
        _ => false,
    }
}

/// Sprite dimensions for the three shapes and four sizes.
const fn sprite_dimensions(shape: u16, size: u16) -> Option<(i32, i32)> {
    Some(match (shape, size) {
        (0, 0) => (8, 8),
        (0, 1) => (16, 16),
        (0, 2) => (32, 32),
        (0, 3) => (64, 64),
        (1, 0) => (16, 8),
        (1, 1) => (32, 8),
        (1, 2) => (32, 16),
        (1, 3) => (64, 32),
        (2, 0) => (8, 16),
        (2, 1) => (8, 32),
        (2, 2) => (16, 32),
        (2, 3) => (32, 64),
        _ => return None,
    })
}

/// Fetches one sprite pixel, or `None` when the tile pixel is transparent.
///
/// The GBA OBJ tile number always addresses 32-byte units. In 2D mapping a tile row advances
/// the tile number by `0x20`; in 1D mapping the next row is the next row of tiles with a
/// 256-colour tile taking two units.
#[allow(clippy::too_many_arguments)]
fn sprite_color(
    one_dimensional: bool,
    colors256: bool,
    base_tile: usize,
    palette_bank: usize,
    x: usize,
    y: usize,
    texture_width: usize,
    char_base: usize,
    vram: &[u8],
    palette: &[u8],
) -> Option<Color> {
    let tile_x = x / 8;
    let tile_y = y / 8;
    let tile_units = if colors256 { 2 } else { 1 };
    let tile = if one_dimensional {
        base_tile + (tile_y * (texture_width / 8) + tile_x) * tile_units
    } else {
        base_tile + tile_y * 0x20 + tile_x
    };
    let address = char_base + tile * 32;
    if colors256 {
        let index = *vram.get(address + (y % 8) * 8 + (x % 8))? as usize;
        (index != 0).then(|| palette_color(palette, 0x100 + index))
    } else {
        let byte = *vram.get(address + (y % 8) * 4 + (x % 8) / 2)?;
        let index = if x & 1 == 0 { byte & 0x0F } else { byte >> 4 };
        if index == 0 {
            return None;
        }
        Some(palette_color(
            palette,
            0x100 + palette_bank * 16 + usize::from(index),
        ))
    }
}

/// Fetches one text-background pixel.
fn text_pixel(
    index: usize,
    x: usize,
    y: usize,
    io: &[u8],
    palette: &[u8],
    vram: &[u8],
) -> Option<Color> {
    let background = Background::ALL[index];
    let cnt = read_u16(io, background.cnt_offset);
    let char_base = usize::from((cnt >> 2) & 3) * 0x4000;
    let map_base = usize::from((cnt >> 8) & 0x1F) * 0x800;
    let colors256 = cnt & 0x0080 != 0;
    let mosaic_enabled = cnt & 0x0040 != 0;
    let (mut sx, mut sy) = (x, y);
    if mosaic_enabled {
        let (mosaic_h, mosaic_v) = mosaic_sizes(io);
        sx -= sx % mosaic_h;
        sy -= sy % mosaic_v;
    }
    let scroll_x = usize::from(read_u16(io, background.hofs_offset) & 0x01FF);
    let scroll_y = usize::from(read_u16(io, background.hofs_offset + 2) & 0x01FF);
    let size = (cnt >> 14) & 3;
    let width_tiles = if size & 1 == 0 { 32 } else { 64 };
    let height_tiles = if size & 2 == 0 { 32 } else { 64 };
    let screen_x = (sx + scroll_x) % (width_tiles * 8);
    let screen_y = (sy + scroll_y) % (height_tiles * 8);
    let block_x = screen_x / 256;
    let block_y = screen_y / 256;
    let block = match size {
        0 => 0,
        1 => block_x,
        2 => block_y,
        _ => block_x + block_y * 2,
    };
    let tile_x = (screen_x % 256) / 8;
    let tile_y = (screen_y % 256) / 8;
    let entry_offset = map_base + block * 0x800 + (tile_y * 32 + tile_x) * 2;
    let entry = read_u16(vram, entry_offset);
    let tile = usize::from(entry & 0x03FF);
    let hflip = entry & 0x0400 != 0;
    let vflip = entry & 0x0800 != 0;
    let palette_bank = usize::from(entry >> 12);
    let mut tile_pixel_x = screen_x % 8;
    let mut tile_pixel_y = screen_y % 8;
    if hflip {
        tile_pixel_x = 7 - tile_pixel_x;
    }
    if vflip {
        tile_pixel_y = 7 - tile_pixel_y;
    }
    if colors256 {
        let address = char_base + tile * 64 + tile_pixel_y * 8 + tile_pixel_x;
        let color_index = *vram.get(address)? as usize;
        if color_index == 0 {
            None
        } else {
            Some(palette_color(palette, color_index))
        }
    } else {
        let address = char_base + tile * 32 + tile_pixel_y * 4 + tile_pixel_x / 2;
        let byte = *vram.get(address)?;
        let color_index = if tile_pixel_x & 1 == 0 {
            byte & 0x0F
        } else {
            byte >> 4
        };
        if color_index == 0 {
            None
        } else {
            Some(palette_color(
                palette,
                palette_bank * 16 + usize::from(color_index),
            ))
        }
    }
}

/// Fetches one bitmap-mode pixel.
/// Fetches one bitmap-mode pixel.
///
/// Modes 3 and 5 are direct colour; mode 4 is 8bpp with palette index 0 transparent. Mode 3
/// has no transparent colour at all. Mode 5 only has a 160×128 bitmap; the rest of the
/// screen shows the backdrop.
#[allow(clippy::too_many_arguments)]
fn bitmap_pixel(
    reference: [i32; 2],
    mode: u8,
    dispcnt: u16,
    x: usize,
    y: usize,
    io: &[u8],
    palette: &[u8],
    vram: &[u8],
) -> Option<Color> {
    let frame = if dispcnt & 0x0010 != 0 { 0xA000 } else { 0 };
    // In bitmap modes BG2 is an affine layer: the same PA/PB/PC/PD and reference
    // registers apply, and the bitmap acts as the texture.
    let pa = i32::from(read_i16(io, 0x20));
    let pb = i32::from(read_i16(io, 0x22));
    let pc = i32::from(read_i16(io, 0x24));
    let pd = i32::from(read_i16(io, 0x26));
    let xs = x as i32;
    let ys = y as i32;
    let sample_x = (reference[0] + pa * xs + pb * ys) >> 8;
    let sample_y = (reference[1] + pc * xs + pd * ys) >> 8;
    match mode {
        3 => {
            if sample_x < 0
                || sample_y < 0
                || sample_x >= SCREEN_WIDTH as i32
                || sample_y >= SCREEN_HEIGHT as i32
            {
                return None;
            }
            let address = (sample_y as usize * SCREEN_WIDTH + sample_x as usize) * 2;
            Some(read_u16(vram, address))
        }
        4 => {
            if sample_x < 0
                || sample_y < 0
                || sample_x >= SCREEN_WIDTH as i32
                || sample_y >= SCREEN_HEIGHT as i32
            {
                return None;
            }
            let address = frame + sample_y as usize * SCREEN_WIDTH + sample_x as usize;
            let index = *vram.get(address)? as usize;
            (index != 0).then(|| palette_color(palette, index))
        }
        5 => {
            if sample_x < 0 || sample_y < 0 || sample_x >= 160 || sample_y >= 128 {
                return None;
            }
            let address = frame + (sample_y as usize * 160 + sample_x as usize) * 2;
            Some(read_u16(vram, address))
        }
        _ => None,
    }
}

/// A palette entry from the 1 KiB palette RAM.
fn palette_color(palette: &[u8], index: usize) -> Color {
    if index >= PALETTE_ENTRIES {
        return 0;
    }
    let offset = index * 2;
    if offset + 1 >= palette.len() {
        return 0;
    }
    u16::from_le_bytes([palette[offset], palette[offset + 1]]) & 0x7FFF
}

/// Picks the front-most candidate.
fn pick_top(candidates: &[Candidate]) -> Option<Candidate> {
    candidates
        .iter()
        .min_by_key(|candidate| candidate.key())
        .copied()
}

/// Picks the candidate immediately behind `top`.
fn pick_second(candidates: &[Candidate], top: Candidate) -> Option<Candidate> {
    let top_key = top.key();
    candidates
        .iter()
        .filter(|candidate| candidate.key() > top_key)
        .min_by_key(|candidate| candidate.key())
        .copied()
}

/// Applies the colour special effects and returns the final pixel.
fn composite(top: Candidate, second: Option<Candidate>, io: &[u8], effects_enabled: bool) -> Color {
    let alpha = read_u16(io, 0x52);
    let eva = u32::from(alpha & 0x1F).min(16);
    let evb = u32::from((alpha >> 8) & 0x1F).min(16);
    // A semi-transparent sprite is always alpha-blended with the pixel below it, without
    // consulting BLDCNT's target bits.
    if top.semi_transparent {
        return match second {
            Some(second) => blend_alpha(top.color, second.color, eva, evb),
            None => top.color,
        };
    }
    let bldcnt = read_u16(io, 0x50);
    let effect = (bldcnt >> 6) & 3;
    if effect == 0 || !effects_enabled {
        return top.color;
    }
    let first_targets = bldcnt & 0x003F;
    if first_targets & top.layer.target_bit() == 0 {
        return top.color;
    }
    let factor = u32::from(read_u16(io, 0x54) & 0x001F).min(16);
    if effect == 2 || effect == 3 {
        return adjust_brightness(top.color, factor, effect == 2);
    }
    // EVA = 16 / EVB = 0 is a pass-through even without a second target.
    if eva == 16 && evb == 0 {
        return top.color;
    }
    // Alpha blending needs a second target layer immediately behind the first.
    let Some(second) = second else {
        return top.color;
    };
    if bldcnt & (second.layer.target_bit() << 8) == 0 {
        return top.color;
    }
    blend_alpha(top.color, second.color, eva, evb)
}

/// Brightens or darkens a BGR555 colour by `factor`/16, truncating like the hardware.
fn adjust_brightness(color: Color, factor: u32, up: bool) -> Color {
    let mut result = 0u16;
    for shift in [0u32, 5, 10] {
        let component = u32::from((color >> shift) & 0x1F);
        let adjusted = if up {
            component + (((31 - component) * factor) >> 4)
        } else {
            component - ((component * factor) >> 4)
        };
        result |= (adjusted as u16 & 0x1F) << shift;
    }
    result
}

/// Alpha-blends two BGR555 colours with the hardware's truncating formula.
fn blend_alpha(top: Color, bottom: Color, eva: u32, evb: u32) -> Color {
    let mut result = 0u16;
    for shift in [0u32, 5, 10] {
        let a = u32::from((top >> shift) & 0x1F);
        let b = u32::from((bottom >> shift) & 0x1F);
        let value = (a * eva + b * evb) >> 4;
        result |= (value.min(31) as u16) << shift;
    }
    result
}

/// The per-pixel window state of one scanline.
struct WindowMasks {
    masks: [u8; SCREEN_WIDTH],
    effects: [bool; SCREEN_WIDTH],
}

impl WindowMasks {
    /// Computes the window masks for a scanline. Bits 0–3 are BG0–BG3, bit 4 OBJ, bit 5 effects.
    ///
    /// The three regions have priority WIN0 > WIN1 > OBJ window > outside. WIN0/WIN1 use the
    /// low bits of WININ; the OBJ window uses WINOUT bits 8–13; everywhere else WINOUT bits
    /// 0–5 apply. With no window enabled WININ/WINOUT are ignored entirely.
    fn new(line: u32, dispcnt: u16, io: &[u8], sprites: &[SpritePixel; SCREEN_WIDTH]) -> Self {
        let win0 = dispcnt & 0x2000 != 0;
        let win1 = dispcnt & 0x4000 != 0;
        let obj_window = dispcnt & 0x8000 != 0;
        let mut masks = [0x3F; SCREEN_WIDTH];
        let mut effects = [true; SCREEN_WIDTH];
        if !win0 && !win1 && !obj_window {
            return Self { masks, effects };
        }
        let winin = (read_u16(io, 0x48) & 0x3F) as u8;
        let winout = read_u16(io, 0x4A);
        let outside = (winout & 0x3F) as u8;
        let inside_obj = ((winout >> 8) & 0x3F) as u8;
        let win0h = read_u16(io, 0x40);
        let win1h = read_u16(io, 0x42);
        let win0v = read_u16(io, 0x44);
        let win1v = read_u16(io, 0x46);
        for (x, mask) in masks.iter_mut().enumerate() {
            let x = x as u32;
            let inside0 = win0
                && in_window(
                    x,
                    line,
                    u32::from(win0h >> 8),
                    u32::from(win0h & 0xFF),
                    u32::from(win0v >> 8),
                    u32::from(win0v & 0xFF),
                );
            let inside1 = win1
                && in_window(
                    x,
                    line,
                    u32::from(win1h >> 8),
                    u32::from(win1h & 0xFF),
                    u32::from(win1v >> 8),
                    u32::from(win1v & 0xFF),
                );
            *mask = if inside0 || inside1 {
                winin
            } else if obj_window && sprites[x as usize].covered {
                inside_obj
            } else {
                outside
            };
            effects[x as usize] = *mask & 0x20 != 0;
        }
        Self { masks, effects }
    }

    /// The layer-enable mask and colour-effect bit for one pixel.
    fn pixel(&self, x: usize) -> (u8, bool) {
        (self.masks[x], self.effects[x])
    }
}

/// Whether `(x, y)` is inside a window rectangle.
///
/// Coordinates are start-inclusive and end-exclusive. A right/bottom edge beyond the screen,
/// or an end before the start, is interpreted as the screen edge (GBATEK's clamping); the
/// fields are 8 bits, so 240 and 160 are the largest encodable edges.
const fn in_window(x: u32, y: u32, x1: u32, x2: u32, y1: u32, y2: u32) -> bool {
    let x2 = if x1 > x2 || x2 > 240 { 240 } else { x2 };
    let y2 = if y1 > y2 || y2 > 160 { 160 } else { y2 };
    x >= x1 && x < x2 && y >= y1 && y < y2
}

/// Reads a little-endian halfword from a byte buffer, or zero when out of bounds.
fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    if offset + 1 >= bytes.len() {
        return 0;
    }
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

/// Reads a signed little-endian halfword.
fn read_i16(bytes: &[u8], offset: usize) -> i16 {
    read_u16(bytes, offset) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffers() -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        (
            vec![0; 0x400],
            vec![0; 0x400],
            vec![0; 0x18000],
            vec![0; 0x400],
        )
    }

    fn write16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn forced_blank_is_white() {
        let (mut io, palette, vram, oam) = buffers();
        write16(&mut io, 0x00, 0x0080);
        let mut ppu = Ppu::new();
        ppu.render_scanline(0, &io, &palette, &vram, &oam);
        assert!(
            ppu.framebuffer()[..SCREEN_WIDTH]
                .iter()
                .all(|pixel| *pixel == FORCED_BLANK_COLOR)
        );
    }

    #[test]
    fn text_background_renders_a_palette_colour() {
        let (mut io, mut palette, mut vram, oam) = buffers();
        write16(&mut io, 0x00, 0x0100); // mode 0, BG0 enabled
        write16(&mut io, 0x08, 0x0004); // char base block 1, 16 colours, map base 0
        write16(&mut palette, 2, 0x001F); // BG palette entry 1 = red
        vram[0x4000] = 0x11; // tile 0, pixel 0 = index 1
        write16(&mut vram, 0, 0x0000); // map entry 0 = tile 0
        let mut ppu = Ppu::new();
        ppu.render_scanline(0, &io, &palette, &vram, &oam);
        assert_eq!(ppu.framebuffer()[0], 0x001F);
    }

    #[test]
    fn mode_three_bitmap_has_no_transparent_colour() {
        let (mut io, mut palette, mut vram, oam) = buffers();
        write16(&mut io, 0x00, 0x0403); // mode 3, BG2 enabled
        write16(&mut io, 0x20, 0x0100); // BG2PA = 1.0
        write16(&mut io, 0x26, 0x0100); // BG2PD = 1.0
        write16(&mut palette, 0, 0x7FFF); // backdrop is white
        write16(&mut vram, 0, 0x0000); // bitmap pixel 0 is black, not transparent
        let mut ppu = Ppu::new();
        ppu.render_scanline(0, &io, &palette, &vram, &oam);
        assert_eq!(ppu.framebuffer()[0], 0x0000);
    }

    #[test]
    fn mode_five_outside_the_bitmap_shows_the_backdrop() {
        let (mut io, mut palette, mut vram, oam) = buffers();
        write16(&mut io, 0x00, 0x0405); // mode 5, BG2 enabled
        write16(&mut io, 0x20, 0x0100);
        write16(&mut io, 0x26, 0x0100);
        write16(&mut palette, 0, 0x1234);
        write16(&mut vram, 0, 0x001F);
        let mut ppu = Ppu::new();
        ppu.render_scanline(0, &io, &palette, &vram, &oam);
        assert_eq!(ppu.framebuffer()[0], 0x001F, "inside the 160-pixel bitmap");
        assert_eq!(ppu.framebuffer()[200], 0x1234, "right of the bitmap");
        ppu.render_scanline(130, &io, &palette, &vram, &oam);
        assert_eq!(ppu.framebuffer()[130 * SCREEN_WIDTH], 0x1234, "below it");
    }

    #[test]
    fn affine_background_samples_its_texture() {
        let (mut io, mut palette, mut vram, oam) = buffers();
        write16(&mut io, 0x00, 0x0401); // mode 1, BG2 enabled
        write16(&mut io, 0x0C, 0x0004); // BG2 char base 1, map base 0, 128x128
        write16(&mut io, 0x20, 0x0100); // PA = 1.0
        write16(&mut io, 0x26, 0x0100); // PD = 1.0
        write16(&mut palette, 2, 0x03E0); // palette entry 1 = green
        vram[0] = 0; // affine map tile 0
        vram[0x4000] = 1; // tile 0, pixel 0 = colour 1
        let mut ppu = Ppu::new();
        ppu.render_scanline(0, &io, &palette, &vram, &oam);
        assert_eq!(ppu.framebuffer()[0], 0x03E0);
    }

    #[test]
    fn affine_map_is_linear_not_split_into_text_blocks() {
        let (mut io, mut palette, mut vram, oam) = buffers();
        write16(&mut io, 0x00, 0x0401); // mode 1, BG2 enabled
        write16(&mut io, 0x0C, 0x4180); // char base 0, map base 1, 256x256
        write16(&mut io, 0x20, 0x0100); // PA = 1.0
        write16(&mut io, 0x26, 0x0100); // PD = 1.0
        write16(&mut palette, 2, 0x001F); // palette entry 1 = red
        vram[0x800] = 1; // map entry for (tx=0, ty=0) = tile 1
        vram[0x48] = 1; // tile 1, row 1 pixel 0 = colour 1
        let mut ppu = Ppu::new();
        ppu.render_scanline(1, &io, &palette, &vram, &oam);
        assert_eq!(ppu.framebuffer()[SCREEN_WIDTH], 0x001F);
    }

    #[test]
    fn a_sprite_renders_over_the_backdrop() {
        let (mut io, mut palette, mut vram, mut oam) = buffers();
        write16(&mut io, 0x00, 0x1000); // OBJ enabled, mode 0
        write16(&mut oam, 0, 0x0000); // y = 0, normal 8x8 square
        write16(&mut oam, 2, 0x0000); // x = 0, size 0
        write16(&mut oam, 4, 0x0000); // tile 0, priority 0, palette bank 0
        vram[0x10000] = 0x11; // OBJ tile 0, pixel 0 = colour 1
        write16(&mut palette, 0x100 * 2 + 2, 0x001F); // OBJ palette entry 1
        let mut ppu = Ppu::new();
        ppu.render_scanline(0, &io, &palette, &vram, &oam);
        assert_eq!(ppu.framebuffer()[0], 0x001F);
        assert_eq!(ppu.framebuffer()[8], 0, "outside the 8x8 sprite");
    }

    #[test]
    fn a_256_colour_sprite_uses_the_high_palette() {
        let (mut io, mut palette, mut vram, mut oam) = buffers();
        write16(&mut io, 0x00, 0x1000); // OBJ enabled, mode 0
        write16(&mut oam, 0, 0x2000); // y = 0, 8x8 square, 256 colours
        write16(&mut oam, 2, 0x0000); // x = 0, size 0
        write16(&mut oam, 4, 0x0000); // tile 0
        vram[0x10000] = 0x01; // OBJ 256-colour tile 0, pixel 0 = colour 1
        write16(&mut palette, 0x100 * 2 + 2, 0x001F); // OBJ palette entry 0x101
        let mut ppu = Ppu::new();
        ppu.render_scanline(0, &io, &palette, &vram, &oam);
        assert_eq!(ppu.framebuffer()[0], 0x001F);
    }

    #[test]
    fn window_coordinates_are_start_inclusive_and_end_exclusive() {
        assert!(in_window(10, 20, 10, 20, 20, 40));
        assert!(!in_window(20, 20, 10, 20, 20, 40));
        assert!(!in_window(9, 20, 10, 20, 20, 40));
        assert!(!in_window(15, 10, 10, 20, 20, 40));
        assert!(!in_window(15, 20, 10, 10, 20, 40), "empty window");
        assert!(in_window(230, 150, 200, 255, 140, 255), "clamped edges");
    }

    #[test]
    fn blending_formulas_match_gbatek() {
        assert_eq!(blend_alpha(0x7FFF, 0x0000, 8, 8), 0x3DEF);
        assert_eq!(adjust_brightness(0x7FFF, 16, false), 0x0000);
        assert_eq!(adjust_brightness(0x0000, 16, true), 0x7FFF);
        assert_eq!(adjust_brightness(0x001F, 8, false), 0x0010);
    }
}
