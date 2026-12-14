// Minimal QuickTime .mov writer for Motion-JPEG frames: no ffmpeg needed.
// Plays in QuickTime, Safari and VLC. Layout: ftyp, mdat (all JPEGs back to
// back), moov (one video track whose sample table points into mdat).
use std::io::Write;
use std::path::{Path, PathBuf};

// One box ("atom"): 4-byte big-endian size, 4-byte type, payload.
fn atom(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 8);
    out.extend((payload.len() as u32 + 8).to_be_bytes());
    out.extend(kind);
    out.extend(payload);
    out
}

fn u16b(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}
fn u32b(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

// Identity transform: 1.0 in 16.16 fixed point, w = 1.0 in 2.30.
const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// Width and height from a JPEG's start-of-frame marker.
pub fn jpeg_size(data: &[u8]) -> Option<(u16, u16)> {
    let mut i = 2;
    while i + 9 < data.len() {
        if data[i] != 0xFF {
            return None;
        }
        let marker = data[i + 1];
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        // SOF0..SOF15, except DHT (C4), JPG (C8), DAC (CC).
        if (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker) {
            let h = u16::from_be_bytes([data[i + 5], data[i + 6]]);
            let w = u16::from_be_bytes([data[i + 7], data[i + 8]]);
            return Some((w, h));
        }
        i += 2 + len;
    }
    None
}

/// Write `frames` (JPEG file, how long it shows in ms) as a .mov file.
pub fn write(path: &Path, frames: &[(PathBuf, u32)], width: u16, height: u16) -> anyhow::Result<()> {
    let sizes: Vec<u32> = frames
        .iter()
        .map(|(f, _)| std::fs::metadata(f).map(|m| m.len() as u32))
        .collect::<Result<_, _>>()?;
    let data_len: u64 = sizes.iter().map(|s| u64::from(*s)).sum();
    anyhow::ensure!(data_len < u64::from(u32::MAX) - 1024, "video over 4 GB");
    let duration: u32 = frames.iter().map(|(_, d)| *d).sum();

    let ftyp = atom(b"ftyp", &[*b"qt  ", u32b(0x200), *b"qt  "].concat());
    let data_start = ftyp.len() as u32 + 8; // after ftyp and the mdat header

    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    out.write_all(&ftyp)?;
    out.write_all(&u32b(data_len as u32 + 8))?;
    out.write_all(b"mdat")?;
    for (f, _) in frames {
        out.write_all(&std::fs::read(f)?)?;
    }

    let mut mvhd = vec![0u8; 4 + 4 + 4]; // version/flags, created, modified
    mvhd.extend(u32b(1000)); // timescale: milliseconds
    mvhd.extend(u32b(duration));
    mvhd.extend(u32b(0x0001_0000)); // rate 1.0
    mvhd.extend(u16b(0x0100)); // volume 1.0
    mvhd.extend([0u8; 10]);
    MATRIX.iter().for_each(|m| mvhd.extend(u32b(*m)));
    mvhd.extend([0u8; 24]); // preview, poster, selection, current time
    mvhd.extend(u32b(2)); // next track id

    let mut tkhd = vec![0, 0, 0, 3]; // version 0, flags: enabled + in movie
    tkhd.extend([0u8; 8]); // created, modified
    tkhd.extend(u32b(1)); // track id
    tkhd.extend([0u8; 4]);
    tkhd.extend(u32b(duration));
    tkhd.extend([0u8; 8 + 2 + 2 + 2 + 2]); // reserved, layer, group, volume, reserved
    MATRIX.iter().for_each(|m| tkhd.extend(u32b(*m)));
    tkhd.extend(u32b(u32::from(width) << 16));
    tkhd.extend(u32b(u32::from(height) << 16));

    let mut mdhd = vec![0u8; 12];
    mdhd.extend(u32b(1000));
    mdhd.extend(u32b(duration));
    mdhd.extend(u16b(0)); // language
    mdhd.extend(u16b(0)); // quality

    let hdlr = |ctype: &[u8; 4], sub: &[u8; 4], name: &str| {
        let mut p = vec![0u8; 4];
        p.extend(ctype);
        p.extend(sub);
        p.extend([0u8; 12]); // manufacturer, flags, mask
        p.push(name.len() as u8);
        p.extend(name.as_bytes());
        atom(b"hdlr", &p)
    };

    let mut entry = vec![0u8; 6]; // reserved
    entry.extend(u16b(1)); // data reference index
    entry.extend([0u8; 2 + 2]); // version, revision
    entry.extend([0u8; 4]); // vendor
    entry.extend(u32b(0)); // temporal quality
    entry.extend(u32b(512)); // spatial quality
    entry.extend(u16b(width));
    entry.extend(u16b(height));
    entry.extend(u32b(72 << 16));
    entry.extend(u32b(72 << 16));
    entry.extend(u32b(0)); // data size
    entry.extend(u16b(1)); // frames per sample
    let mut name = [0u8; 32];
    name[0] = 10;
    name[1..11].copy_from_slice(b"Photo-JPEG");
    entry.extend(name);
    entry.extend(u16b(24)); // depth
    entry.extend(u16b(0xFFFF)); // no color table
    let mut stsd = vec![0u8; 4];
    stsd.extend(u32b(1));
    stsd.extend(atom(b"jpeg", &entry));

    let mut stts = vec![0u8; 4];
    stts.extend(u32b(frames.len() as u32));
    for (_, d) in frames {
        stts.extend(u32b(1));
        stts.extend(u32b(*d));
    }
    let mut stsc = vec![0u8; 4]; // every sample in one chunk
    stsc.extend(u32b(1));
    stsc.extend(u32b(1));
    stsc.extend(u32b(frames.len() as u32));
    stsc.extend(u32b(1));
    let mut stsz = vec![0u8; 4];
    stsz.extend(u32b(0)); // sizes differ
    stsz.extend(u32b(frames.len() as u32));
    sizes.iter().for_each(|s| stsz.extend(u32b(*s)));
    let mut stco = vec![0u8; 4];
    stco.extend(u32b(1));
    stco.extend(u32b(data_start));

    let stbl = [atom(b"stsd", &stsd), atom(b"stts", &stts), atom(b"stsc", &stsc), atom(b"stsz", &stsz), atom(b"stco", &stco)].concat();
    let mut dref = vec![0u8; 4];
    dref.extend(u32b(1));
    dref.extend(atom(b"alis", &[0, 0, 0, 1])); // data is in this file
    let minf = [
        atom(b"vmhd", &[0, 0, 0, 1, 0, 0x40, 0, 0, 0, 0, 0, 0]),
        hdlr(b"dhlr", b"alis", "DataHandler"),
        atom(b"dinf", &atom(b"dref", &dref)),
        atom(b"stbl", &stbl),
    ]
    .concat();
    let mdia = [atom(b"mdhd", &mdhd), hdlr(b"mhlr", b"vide", "VideoHandler"), atom(b"minf", &minf)].concat();
    let trak = [atom(b"tkhd", &tkhd), atom(b"mdia", &mdia)].concat();
    let moov = atom(b"moov", &[atom(b"mvhd", &mvhd), atom(b"trak", &trak)].concat());
    out.write_all(&moov)?;
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_jpeg_size() {
        // SOI, then SOF0 with height 2, width 3.
        let jpeg = [0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x02, 0x00, 0x03, 0x03, 0, 0, 0, 0];
        assert_eq!(jpeg_size(&jpeg), Some((3, 2)));
    }
}
