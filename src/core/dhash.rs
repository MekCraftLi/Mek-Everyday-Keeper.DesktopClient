/// Computes a 64-bit difference hash (dHash) over an RGBA buffer by sampling a 9x8 grayscale grid.
pub fn compute_rgba_dhash(width: u32, height: u32, rgba: &[u8]) -> u64 {
    if width == 0 || height == 0 || rgba.len() < (width as usize * height as usize * 4) {
        return 0;
    }

    let mut grid = [0u16; 9 * 8];
    for gy in 0..8usize {
        let y = (gy * height as usize) / 8;
        for gx in 0..9usize {
            let x = (gx * width as usize) / 9;
            let idx = (y * width as usize + x) * 4;
            let r = rgba[idx] as u16;
            let g = rgba[idx + 1] as u16;
            let b = rgba[idx + 2] as u16;
            // Integer luminance approximation: 0.299R + 0.587G + 0.114B
            grid[gy * 9 + gx] = (r * 77 + g * 150 + b * 29) >> 8;
        }
    }

    let mut hash: u64 = 0;
    let mut bit = 0u32;
    for gy in 0..8usize {
        for gx in 0..8usize {
            if grid[gy * 9 + gx] > grid[gy * 9 + gx + 1] {
                hash |= 1u64 << bit;
            }
            bit += 1;
        }
    }
    hash
}

pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

pub fn format_dhash(hash: u64) -> String {
    format!("{:016x}", hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_and_slightly_changed_frames_have_low_distance() {
        let w = 18u32;
        let h = 16u32;
        let mut frame1 = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let v = ((x * 14) % 255) as u8;
                frame1[idx] = v;
                frame1[idx + 1] = v;
                frame1[idx + 2] = v;
                frame1[idx + 3] = 255;
            }
        }
        let mut frame2 = frame1.clone();
        frame2[0] = frame2[0].saturating_add(1);

        let h1 = compute_rgba_dhash(w, h, &frame1);
        let h2 = compute_rgba_dhash(w, h, &frame2);
        assert_eq!(hamming_distance(h1, h1), 0);
        assert!(hamming_distance(h1, h2) <= 2);
    }
}
