//! Finds exact places in MP3 files. Browsers only guess where a moment is in an MP3,
//! which can be seconds out, so the page is given the file from the right place instead.

use std::{
    fs::File,
    io::{BufReader, Read},
    path::Path,
};

use crate::Error;

/// How many frames there are between marked places. This is about a fifth of a second.
const GROUP: usize = 8;

pub struct Index {
    /// Where each group of frames begins in the file.
    pub starts: Vec<u64>,
    /// The length of each group, in seconds.
    pub step: f64,
}

struct Frame {
    size: usize,
    samples: usize,
    rate: usize,
}

fn frame(head: [u8; 4]) -> Option<Frame> {
    const RATES: [usize; 3] = [44100, 48000, 32000];
    const FULL: [usize; 14] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
    const HALF: [usize; 14] = [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    // Every frame begins with eleven 1s, and this only accepts layer 3.
    if head[0] != 0xff || head[1] & 0xe6 != 0xe2 {
        return None;
    }
    let version = (head[1] >> 3) & 3;
    let bits = (head[2] >> 4) as usize;
    let rate = *RATES.get(((head[2] >> 2) & 3) as usize)?;
    if version == 1 || bits == 0 || bits == 15 {
        return None;
    }
    let (rate, samples, bits) = match version {
        3 => (rate, 1152, FULL[bits - 1]),
        2 => (rate / 2, 576, HALF[bits - 1]),
        _ => (rate / 4, 576, HALF[bits - 1]),
    };
    let padding = ((head[2] >> 1) & 1) as usize;
    Some(Frame { size: samples * bits * 125 / rate + padding, samples, rate })
}

impl Index {
    pub fn new(path: &Path) -> Result<Self, Error> {
        Self::read(File::open(path)?)
    }

    fn read(source: impl Read) -> Result<Self, Error> {
        let mut source = BufReader::with_capacity(1 << 20, source);
        let mut index = Self { starts: Vec::new(), step: 0.0 };
        let mut head = [0; 4];
        let mut body = [0; 4096];
        let (mut at, mut count) = (0u64, 0);
        if source.read_exact(&mut head).is_err() {
            return Err("This MP3 file is empty.".into());
        }
        loop {
            // Tags such as the title and cover come before the sound.
            if &head[..3] == b"ID3" {
                let mut rest = [0; 6];
                source.read_exact(&mut rest)?;
                let size = rest[2..].iter().fold(0u64, |n, b| (n << 7) | (b & 0x7f) as u64);
                std::io::copy(&mut source.by_ref().take(size), &mut std::io::sink())?;
                at += 10 + size;
                if source.read_exact(&mut head).is_err() {
                    break;
                }
                continue;
            }
            let Some(found) = frame(head).filter(|f| f.size > 4) else {
                // Not a frame, so look one byte further on.
                head.rotate_left(1);
                at += 1;
                if source.read_exact(&mut head[3..]).is_err() {
                    break;
                }
                continue;
            };
            let data = &mut body[..found.size - 4];
            if source.read_exact(data).is_err() {
                break;
            }
            // The first frame can hold notes about the file instead of sound.
            let notes = |name: &[u8]| data.windows(4).take(40).any(|w| w == name);
            let silent =
                count == 0 && index.starts.is_empty() && (notes(b"Xing") || notes(b"Info") || notes(b"VBRI"));
            if !silent {
                if count % GROUP == 0 {
                    index.starts.push(at);
                }
                count += 1;
                index.step = (GROUP * found.samples) as f64 / found.rate as f64;
            }
            at += found.size as u64;
            if source.read_exact(&mut head).is_err() {
                break;
            }
        }
        if index.starts.is_empty() {
            return Err("No sound was found in this MP3 file.".into());
        }
        Ok(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_every_group_of_frames() {
        // Frames of 128 kbps (417 bytes) and 64 kbps (208 bytes) at 44.1 kHz.
        let mut file = b"ID3\x03\x00\x00\x00\x00\x00\x05hello".to_vec();
        let mut add = |bits: u8, size: usize, note: &[u8]| {
            let mut one = vec![0xff, 0xfb, bits, 0];
            one.resize(size, 0);
            one[36..36 + note.len()].copy_from_slice(note);
            file.extend(one);
        };
        add(0x90, 417, b"Xing");
        for n in 0..20 {
            if n % 2 == 0 { add(0x90, 417, b"") } else { add(0x50, 208, b"") }
        }
        let index = Index::read(file.as_slice()).unwrap();
        assert_eq!(index.starts, [432, 432 + 2500, 432 + 5000]);
        assert!((index.step - 0.20898).abs() < 1e-4);
    }
}
