use crate::{Gpu, Image, ImageFormat, MaskFormat};

impl Gpu {
    /// Stream tightly packed RGBA32F rows through one reusable staging buffer.
    /// The requested band is capped at 256 rows and the device buffer limit.
    pub fn download_rows(&self, img: &Image, band_rows: u32, mut f: impl FnMut(u32, u32, &[f32]) -> anyhow::Result<()>) -> anyhow::Result<()> {
        let converted;
        let img = match img.format() {
            ImageFormat::Rgba32Float => img,
            ImageFormat::Mask(_) => { converted = self.copy(img); &converted }
        };
        anyhow::ensure!(band_rows > 0, "readback bands must be nonempty");
        let rows = band_rows.min(256).min(Self::transfer_rows(img.width(), 16, self.device.limits().max_buffer_size)).min(img.height());
        let pitch = (img.width() * 16).div_ceil(256) * 256;
        let buffer = self.readback_buffer(u64::from(pitch) * u64::from(rows));
        let mut pixels = vec![0.0; img.width() as usize * rows as usize * 4];
        for y in (0..img.height()).step_by(rows as usize) {
            let height = rows.min(img.height() - y);
            let band = &mut pixels[..img.width() as usize * height as usize * 4];
            self.readback_band(img, y, height, pitch, &buffer, band)?;
            f(y, height, band)?;
        }
        Ok(())
    }

    /// Pull a row range into caller-owned storage, using at most 256 staging rows.
    pub fn download_row_range(&self, img: &Image, y0: u32, rows: u32, out: &mut [f32]) -> anyhow::Result<()> {
        let converted;
        let img = match img.format() {
            ImageFormat::Rgba32Float => img,
            ImageFormat::Mask(_) => { converted = self.copy(img); &converted }
        };
        anyhow::ensure!(y0 <= img.height() && rows <= img.height() - y0, "invalid readback row range");
        anyhow::ensure!(out.len() == img.width() as usize * rows as usize * 4, "invalid readback destination length");
        if rows == 0 { return Ok(()); }
        let band_rows = rows.min(256).min(Self::transfer_rows(img.width(), 16, self.device.limits().max_buffer_size));
        let pitch = (img.width() * 16).div_ceil(256) * 256;
        let buffer = self.readback_buffer(u64::from(pitch) * u64::from(band_rows));
        let stride = img.width() as usize * 4;
        for y in (0..rows).step_by(band_rows as usize) {
            let height = band_rows.min(rows - y);
            self.readback_band(img, y0 + y, height, pitch, &buffer, &mut out[y as usize * stride..(y + height) as usize * stride])?;
        }
        Ok(())
    }

    fn readback_buffer(&self, size: u64) -> crate::TrackedBuffer {
        self.track_buffer(self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Moya bounded readback"), size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        }))
    }

    fn readback_band(&self, img: &Image, y: u32, rows: u32, pitch: u32, buffer: &wgpu::Buffer, out: &mut [f32]) -> anyhow::Result<()> {
        let row_bytes = img.width() as usize * 16;
        self.readback_raw_band(img, y, rows, pitch, buffer, |bytes| {
            for (target, source) in out.chunks_exact_mut(img.width() as usize * 4).zip(bytes.chunks_exact(pitch as usize)) {
                target.copy_from_slice(bytemuck::cast_slice(&source[..row_bytes]));
            }
        })
    }

    fn readback_raw_band(&self, img: &Image, y: u32, rows: u32, pitch: u32, buffer: &wgpu::Buffer, f: impl FnOnce(&[u8])) -> anyhow::Result<()> {
        self.record(None, |encoder| {
            let mut source = img.texture.as_image_copy();
            source.origin.y = y;
            encoder.copy_texture_to_buffer(source, wgpu::TexelCopyBufferInfo {
                buffer, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(pitch), rows_per_image: Some(rows) },
            }, wgpu::Extent3d { width: img.width(), height: rows, depth_or_array_layers: 1 });
        });
        self.flush();
        let (tx, rx) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |result| { let _ = tx.send(result); });
        self.device.poll(wgpu::PollType::wait_indefinitely())?;
        rx.recv()??;
        let bytes = buffer.slice(..).get_mapped_range()?;
        f(&bytes);
        drop(bytes);
        buffer.unmap();
        Ok(())
    }

    /// Resident mask storage: one channel (`mask_format`: R16Unorm 2 B/px or R32Float 4 B/px)
    /// holding exactly `code as f32 / 65535.0` in `.r`. Shaders read it as `texture_2d<f32>`
    /// (g/b read 0, a reads 1), so consumers must use only the red channel. Never a storage target.
    pub fn upload_mask_u16(&self, w: u32, h: u32, gray: &[u16]) -> Image {
        assert_eq!(gray.len(), w as usize * h as usize);
        self.flush();
        let image = self.mask_image(w, h);
        self.write_mask_rows(&image, 0, 0, w, h, gray);
        image
    }

    /// An all-zero mask image (see `upload_mask_u16`), written in bounded bands of zeros.
    pub fn mask_zeros(&self, w: u32, h: u32) -> Image {
        self.flush();
        let image = self.mask_image(w, h);
        let rows = 256.min(h);
        let zeros = vec![0u16; w as usize * rows as usize];
        for y in (0..h).step_by(rows as usize) {
            let height = rows.min(h - y);
            self.write_mask_rows(&image, 0, y, w, height, &zeros[..w as usize * height as usize]);
        }
        image
    }

    /// Overwrite a nonempty rectangle of a mask image directly from a full-width strided CPU mask
    /// buffer (`full_stride >= img.width()`), avoiding any intermediate CPU sub-rect `Vec<u16>` copy.
    pub fn write_mask_subrect(&self, img: &Image, x: u32, y: u32, w: u32, h: u32, full_gray: &[u16], full_stride: u32) {
        assert!(w > 0 && h > 0, "regions must be nonempty");
        assert!(x <= img.width() && w <= img.width() - x);
        assert!(y <= img.height() && h <= img.height() - y);
        assert!(full_stride >= x + w, "stride must cover subrect");
        let min_len = (y + h - 1) as usize * full_stride as usize + (x + w) as usize;
        assert!(full_gray.len() >= min_len, "strided mask buffer too short");
        self.flush();
        let ImageFormat::Mask(mask_format) = img.format() else {
            panic!("write_mask_subrect requires a mask image");
        };
        let cap = self.device.limits().max_buffer_size;
        let mut target = img.texture.as_image_copy();
        target.origin = wgpu::Origin3d { x, y, z: 0 };
        match mask_format {
            MaskFormat::R16Unorm => {
                let rows = Self::transfer_rows(full_stride, 2, cap);
                for r in (0..h).step_by(rows as usize) {
                    let height = rows.min(h - r);
                    let start = (y + r) as usize * full_stride as usize + x as usize;
                    let end = (y + r + height - 1) as usize * full_stride as usize + (x + w) as usize;
                    let mut band_target = target.clone();
                    band_target.origin.y += r;
                    self.queue.write_texture(
                        band_target,
                        bytemuck::cast_slice(&full_gray[start..end]),
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(full_stride * 2),
                            rows_per_image: Some(height),
                        },
                        wgpu::Extent3d { width: w, height, depth_or_array_layers: 1 },
                    );
                    self.queue.submit([]);
                }
            }
            MaskFormat::R32Float => {
                let rows = 256.min(h).min(Self::transfer_rows(w, 4, cap));
                let mut band = vec![0.0f32; w as usize * rows as usize];
                for r in (0..h).step_by(rows as usize) {
                    let height = rows.min(h - r);
                    let dst = &mut band[..w as usize * height as usize];
                    for row in 0..height as usize {
                        let src_start = (y as usize + r as usize + row) * full_stride as usize + x as usize;
                        let src_row = &full_gray[src_start..src_start + w as usize];
                        for (p, &value) in dst[row * w as usize..(row + 1) * w as usize].iter_mut().zip(src_row) {
                            *p = value as f32 / 65535.0;
                        }
                    }
                    let mut band_target = target.clone();
                    band_target.origin.y += r;
                    self.upload_bands(band_target, wgpu::Extent3d { width: w, height, depth_or_array_layers: 1 }, 4, dst, cap);
                }
            }
        }
    }

    /// Overwrite a nonempty rectangle of a mask image with tightly packed u16 codes.
    /// Pending operations are submitted first so existing consumers see the old pixels.
    pub fn write_mask_region(&self, img: &Image, x: u32, y: u32, w: u32, h: u32, gray: &[u16]) {
        assert!(w > 0 && h > 0, "regions must be nonempty");
        assert!(x <= img.width() && w <= img.width() - x);
        assert!(y <= img.height() && h <= img.height() - y);
        assert_eq!(gray.len(), w as usize * h as usize);
        self.flush();
        self.write_mask_rows(img, x, y, w, h, gray);
    }

    fn write_mask_rows(&self, img: &Image, x: u32, y: u32, w: u32, h: u32, gray: &[u16]) {
        let ImageFormat::Mask(mask_format) = img.format() else {
            panic!("write_mask_region requires a mask image");
        };
        let cap = self.device.limits().max_buffer_size;
        let mut target = img.texture.as_image_copy();
        target.origin = wgpu::Origin3d { x, y, z: 0 };
        match mask_format {
            MaskFormat::R16Unorm => {
                self.upload_bands(target, wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 }, 2, gray, cap);
            }
            MaskFormat::R32Float => {
                // R32Float: expand at most 256 rows at a time.
                let rows = 256.min(h).min(Self::transfer_rows(w, 4, cap));
                let mut band = vec![0.0f32; w as usize * rows as usize];
                for r in (0..h).step_by(rows as usize) {
                    let height = rows.min(h - r);
                    let band = &mut band[..w as usize * height as usize];
                    for (p, &value) in band.iter_mut().zip(&gray[r as usize * w as usize..(r + height) as usize * w as usize]) {
                        *p = value as f32 / 65535.0;
                    }
                    let mut target = target.clone();
                    target.origin.y += r;
                    self.upload_bands(target, wgpu::Extent3d { width: w, height, depth_or_array_layers: 1 }, 4, band, cap);
                }
            }
        }
    }

    /// True when `mask_format` (set to R16Unorm by the caller) reads all 65536 codes back as
    /// exactly `code as f32 / 65535.0`.
    pub(crate) fn mask_format_is_exact(&self) -> bool {
        let codes: Vec<u16> = (0..=u16::MAX).collect();
        let image = self.upload_mask_u16(256, 256, &codes);
        let rgba = self.download_rgba32f(&image);
        rgba.chunks_exact(4).zip(&codes).all(|(p, &c)| p[0].to_bits() == (c as f32 / 65535.0).to_bits())
    }

    /// Upload 16-bit mask codes as exactly `code as f32 / 65535.0` grayscale.
    /// CPU expansion is bounded to 256 rows, not the full image.
    pub fn upload_gray_u16(&self, w: u32, h: u32, gray: &[u16]) -> Image {
        assert_eq!(gray.len(), w as usize * h as usize);
        self.flush();
        let image = self.image(w, h);
        let rows = 256.min(h).min(Self::transfer_rows(w, 16, self.device.limits().max_buffer_size));
        let mut rgba = vec![0.0; w as usize * rows as usize * 4];
        for y in (0..h).step_by(rows as usize) {
            let height = rows.min(h - y);
            let band = &mut rgba[..w as usize * height as usize * 4];
            for (p, &value) in band.chunks_exact_mut(4).zip(&gray[y as usize * w as usize..(y + height) as usize * w as usize]) {
                let v = value as f32 / 65535.0;
                p.copy_from_slice(&[v, v, v, 1.0]);
            }
            let mut target = image.texture.as_image_copy();
            target.origin.y = y;
            self.upload_bands(target, wgpu::Extent3d { width: w, height, depth_or_array_layers: 1 }, 16, band, self.device.limits().max_buffer_size);
        }
        image
    }

    /// Quantize the red channel with the same clamp/round as CPU mask history.
    pub fn download_gray_u16(&self, img: &Image) -> Vec<u16> {
        let (w, h) = (img.width(), img.height());
        let mut gray = Vec::with_capacity(w as usize * h as usize);
        match img.format() {
            ImageFormat::Mask(MaskFormat::R16Unorm) => {
                let rows = 256.min(Self::transfer_rows(w, 2, self.device.limits().max_buffer_size)).min(h);
                let pitch = (w * 2).div_ceil(256) * 256;
                let buffer = self.readback_buffer(u64::from(pitch) * u64::from(rows));
                let row_bytes = w as usize * 2;
                for y in (0..h).step_by(rows as usize) {
                    let height = rows.min(h - y);
                    self.readback_raw_band(img, y, height, pitch, &buffer, |bytes| {
                        for row in bytes[..height as usize * pitch as usize].chunks_exact(pitch as usize) {
                            gray.extend_from_slice(bytemuck::cast_slice(&row[..row_bytes]));
                        }
                    }).expect("GPU mask readback failed");
                }
            }
            ImageFormat::Mask(MaskFormat::R32Float) => {
                let rows = 256.min(Self::transfer_rows(w, 4, self.device.limits().max_buffer_size)).min(h);
                let pitch = (w * 4).div_ceil(256) * 256;
                let buffer = self.readback_buffer(u64::from(pitch) * u64::from(rows));
                let row_bytes = w as usize * 4;
                for y in (0..h).step_by(rows as usize) {
                    let height = rows.min(h - y);
                    self.readback_raw_band(img, y, height, pitch, &buffer, |bytes| {
                        for row in bytes[..height as usize * pitch as usize].chunks_exact(pitch as usize) {
                            let floats: &[f32] = bytemuck::cast_slice(&row[..row_bytes]);
                            gray.extend(floats.iter().map(|&v| (v.clamp(0.0, 1.0) * 65535.0).round() as u16));
                        }
                    }).expect("GPU mask readback failed");
                }
            }
            ImageFormat::Rgba32Float => {
                self.download_rows(img, 256, |_, _, rgba| {
                    gray.extend(rgba.chunks_exact(4).map(|p| (p[0].clamp(0.0, 1.0) * 65535.0).round() as u16));
                    Ok(())
                }).expect("GPU mask readback failed");
            }
        }
        gray
    }
}
