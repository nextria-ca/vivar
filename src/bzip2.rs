//! bzip2 decompression, written out in full like `zstd.rs`: the older conda
//! packages (`.tar.bz2`) exist in no other format. Every block's checksum is
//! checked.

use anyhow::{anyhow, bail, Result};

const BLOCK: u64 = 0x3141_5926_5359;
const END: u64 = 0x1772_4538_5090;
/// Symbols coded with one table before the next selector applies.
const GROUP: usize = 50;
const MAX_CODE: usize = 20;

/// Decompresses every stream in `data` and concatenates the results. What
/// follows the last one and is no stream is ignored, as bzip2 does.
pub fn decompress(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut bits = Bits { data, bit: 0 };
    let crc_table = crc_table();
    loop {
        if bits.take(24)? != 0x42_5A68 {
            bail!("not a bzip2 stream");
        }
        let level = match bits.take(8)? {
            l @ 0x31..=0x39 => (l - 0x30) as usize,
            _ => bail!("not a bzip2 stream"),
        };
        let mut combined = 0u32;
        loop {
            match bits.take(48)? {
                BLOCK => {
                    let expected = bits.take(32)? as u32;
                    let start = out.len();
                    block(&mut bits, level * 100_000, &mut out)?;
                    let crc = checksum(&crc_table, &out[start..]);
                    if crc != expected {
                        bail!("damaged bzip2 stream (block checksum)");
                    }
                    combined = combined.rotate_left(1) ^ crc;
                }
                END => break,
                _ => bail!("damaged bzip2 stream (no block where one should start)"),
            }
        }
        if bits.take(32)? as u32 != combined {
            bail!("damaged bzip2 stream (stream checksum)");
        }
        // The next stream, if any, starts on a whole byte.
        bits.bit = bits.bit.div_ceil(8) * 8;
        let rest = data.get((bits.bit / 8) as usize..).unwrap_or_default();
        if !rest.starts_with(b"BZh") {
            return Ok(out);
        }
    }
}

/// Reads bits, the highest of each byte first.
struct Bits<'a> {
    data: &'a [u8],
    bit: u64,
}

impl Bits<'_> {
    fn one(&mut self) -> Result<usize> {
        let byte = self
            .data
            .get((self.bit / 8) as usize)
            .ok_or_else(|| anyhow!("bzip2 stream cut short"))?;
        let bit = byte >> (7 - self.bit % 8) & 1;
        self.bit += 1;
        Ok(bit as usize)
    }

    fn take(&mut self, count: u32) -> Result<u64> {
        let mut value = 0;
        for _ in 0..count {
            value = value << 1 | self.one()? as u64;
        }
        Ok(value)
    }
}

/// A canonical Huffman code, by code length.
struct Code {
    /// Per length: the first code, how many there are, where they sit in `symbols`.
    first: [usize; MAX_CODE + 1],
    count: [usize; MAX_CODE + 1],
    at: [usize; MAX_CODE + 1],
    symbols: Vec<u16>,
}

impl Code {
    fn new(lengths: &[usize]) -> Code {
        let mut code = Code {
            first: [0; MAX_CODE + 1],
            count: [0; MAX_CODE + 1],
            at: [0; MAX_CODE + 1],
            symbols: Vec::with_capacity(lengths.len()),
        };
        let mut next = 0;
        for length in 1..=MAX_CODE {
            next <<= 1;
            code.first[length] = next;
            code.at[length] = code.symbols.len();
            for (symbol, _) in lengths.iter().enumerate().filter(|(_, l)| **l == length) {
                code.symbols.push(symbol as u16);
            }
            code.count[length] = code.symbols.len() - code.at[length];
            next += code.count[length];
        }
        code
    }

    fn read(&self, bits: &mut Bits) -> Result<usize> {
        let mut value = 0;
        for length in 1..=MAX_CODE {
            value = value << 1 | bits.one()?;
            // Below the first code of this length only in a damaged table.
            if let Some(i) = value.checked_sub(self.first[length]) {
                if i < self.count[length] {
                    return Ok(self.symbols[self.at[length] + i] as usize);
                }
            }
        }
        bail!("damaged bzip2 stream (unknown code)")
    }
}

/// Moves the item at `i` to the front and returns it.
fn to_front(list: &mut [u8], i: usize) -> Result<u8> {
    let item = *list
        .get(i)
        .ok_or_else(|| anyhow!("damaged bzip2 stream (bad index)"))?;
    list.copy_within(0..i, 1);
    list[0] = item;
    Ok(item)
}

fn block(bits: &mut Bits, limit: usize, out: &mut Vec<u8>) -> Result<()> {
    if bits.one()? == 1 {
        bail!("bzip2 stream with randomised blocks (made by a version before 0.9.5)");
    }
    let origin = bits.take(24)? as usize;

    // The bytes that occur, 16 ranges of 16.
    let ranges = bits.take(16)?;
    let mut used: Vec<u8> = Vec::new();
    for range in 0..16u8 {
        if ranges >> (15 - range) & 1 == 1 {
            let set = bits.take(16)?;
            used.extend(
                (0..16u8)
                    .filter(|b| set >> (15 - b) & 1 == 1)
                    .map(|b| range << 4 | b),
            );
        }
    }
    if used.is_empty() {
        bail!("damaged bzip2 stream (empty block)");
    }

    // Which code each run of 50 symbols uses.
    let codes = bits.take(3)? as usize;
    let selectors = bits.take(15)? as usize;
    if !(2..=6).contains(&codes) || selectors == 0 {
        bail!("damaged bzip2 stream (code tables)");
    }
    let mut order: Vec<u8> = (0..codes as u8).collect();
    let mut uses = Vec::with_capacity(selectors);
    for _ in 0..selectors {
        let mut i = 0;
        while bits.one()? == 1 {
            i += 1;
            if i >= codes {
                bail!("damaged bzip2 stream (selector)");
            }
        }
        uses.push(to_front(&mut order, i)? as usize);
    }
    let symbols = used.len() + 2;
    let mut tables = Vec::with_capacity(codes);
    for _ in 0..codes {
        let mut length = bits.take(5)? as usize;
        let mut lengths = Vec::with_capacity(symbols);
        for _ in 0..symbols {
            loop {
                if !(1..=MAX_CODE).contains(&length) {
                    bail!("damaged bzip2 stream (code length)");
                }
                if bits.one()? == 0 {
                    break;
                }
                if bits.one()? == 0 {
                    length += 1;
                } else {
                    length -= 1;
                }
            }
            lengths.push(length);
        }
        tables.push(Code::new(&lengths));
    }

    // Symbols: runs of the front byte (two symbols, as digits), other bytes by
    // their place in the list, and the end of the block.
    let mut sorted: Vec<u32> = Vec::new();
    let mut counts = [0usize; 256];
    let mut run = 0usize;
    let mut digit = 1usize;
    let mut read = 0;
    loop {
        let table = uses
            .get(read / GROUP)
            .ok_or_else(|| anyhow!("damaged bzip2 stream (no code left)"))?;
        read += 1;
        let symbol = tables[*table].read(bits)?;
        if symbol <= 1 {
            run += digit << symbol;
            digit <<= 1;
            if run > limit {
                bail!("damaged bzip2 stream (block too long)");
            }
            continue;
        }
        if run > 0 {
            let byte = used[0];
            if sorted.len() + run > limit {
                bail!("damaged bzip2 stream (block too long)");
            }
            counts[byte as usize] += run;
            sorted.resize(sorted.len() + run, byte as u32);
            run = 0;
        }
        digit = 1;
        if symbol == symbols - 1 {
            break;
        }
        let byte = to_front(&mut used, symbol - 1)?;
        if sorted.len() >= limit {
            bail!("damaged bzip2 stream (block too long)");
        }
        counts[byte as usize] += 1;
        sorted.push(byte as u32);
    }
    if origin >= sorted.len() {
        bail!("damaged bzip2 stream (origin)");
    }

    // Undo the Burrows-Wheeler transform: each entry gets, above its byte, the
    // place of the entry that follows it in the text.
    let mut place = 0;
    for count in counts.iter_mut() {
        let here = place;
        place += *count;
        *count = here;
    }
    for i in 0..sorted.len() {
        let byte = (sorted[i] & 0xFF) as usize;
        sorted[counts[byte]] |= (i as u32) << 8;
        counts[byte] += 1;
    }

    // Undo the first run-length step: after four equal bytes comes how many more.
    let mut at = (sorted[origin] >> 8) as usize;
    let mut last = None;
    let mut repeats = 0;
    for _ in 0..sorted.len() {
        let entry = sorted[at];
        at = (entry >> 8) as usize;
        let byte = entry as u8;
        if repeats == 4 {
            out.resize(out.len() + byte as usize, last.unwrap_or_default());
            last = None;
            repeats = 0;
            continue;
        }
        repeats = if last == Some(byte) { repeats + 1 } else { 1 };
        last = Some(byte);
        out.push(byte);
    }
    if repeats == 4 {
        bail!("damaged bzip2 stream (run without its length)");
    }
    Ok(())
}

fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    for (i, entry) in table.iter_mut().enumerate() {
        *entry = (0..8).fold((i as u32) << 24, |crc, _| {
            crc << 1 ^ if crc >> 31 == 1 { 0x04C1_1DB7 } else { 0 }
        });
    }
    table
}

fn checksum(table: &[u32; 256], bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, b| {
        crc << 8 ^ table[(crc >> 24) as usize ^ *b as usize]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    /// "vivar " three times, 1000 a, four b, five c.
    const RUNS: &str = "425a683931415926535915e4fae9000015d181e00040003820110000800008200021\
         15069a3d4201a69a3756c796079c07196f69a6364d07c5dc914e142405793eba40";
    /// "one ", nothing, "two": three streams.
    const STREAMS: &str = "425a6839314159265359cfbaa0b4000001910040000201a000219a68334d0cbc5dc9\
         14e142433eea82d0425a683917724538509000000000425a6839314159265359cddc\
         8d9a0000008180000084802000219819846177245385090cddc8d9a0";
    /// 250,000 bytes counting 0 to 16, in blocks of 100,000.
    const BLOCKS: &str = "425a68313141592653595eb39965000b7ce0007fffc0003000b80a1a698002869a60\
         004d550260263d5022cf19022ca408b39022c9408b45022fca045aa8116ca045ba81\
         170a045ca81174a045da8117f5022f1408bd5022f8c50564994d676e8ff55400e5bb\
         8001ffff0000c002e02869a6000a1a69800135551e8004d3d5022f8a045f5408b0a0\
         45928116da48116b2045b481161408b75022e1408b95022e9408bb5022f1408bf281\
         17aa045fcc50564994d644509ba2800ceef8001ffff0000c002cd0a1a69800135551\
         84c09b40a554600030022f8022fa022c80459808b40116a022fc022d85529e6e02a7\
         002a7202a74150bfd5542f2aaa16a022c008bd177245385090dccbf1b4";

    #[test]
    fn unpacks_runs_streams_and_blocks() {
        let runs = [
            b"vivar ".repeat(3),
            vec![b'a'; 1000],
            vec![b'b'; 4],
            vec![b'c'; 5],
        ]
        .concat();
        assert_eq!(decompress(&unhex(RUNS)).unwrap(), runs);
        assert_eq!(decompress(&unhex(STREAMS)).unwrap(), b"one two");
        let padded = [unhex(STREAMS), vec![0; 512]].concat();
        assert_eq!(decompress(&padded).unwrap(), b"one two");
        let counting: Vec<u8> = (0..250_000).map(|i| (i % 17) as u8).collect();
        assert!(decompress(&unhex(BLOCKS)).unwrap() == counting);
    }

    #[test]
    fn refuses_what_is_damaged() {
        let whole = unhex(RUNS);
        for end in 0..whole.len() {
            assert!(decompress(&whole[..end]).is_err(), "cut at {end}");
        }
        for bit in 0..whole.len() * 8 {
            let mut bad = whole.clone();
            bad[bit / 8] ^= 1 << (bit % 8);
            // A change nothing reads (a code no symbol uses, say) changes nothing.
            if let Ok(out) = decompress(&bad) {
                assert_eq!(out, decompress(&whole).unwrap(), "bit {bit}");
            }
        }
        assert!(decompress(b"PK").is_err());
        // Four A, with checksums to match, but not how many more follow.
        let short = "425a6831314159265359e16e657100000004002000200020a02898bb9229c284870b732b88";
        assert!(decompress(&unhex(short)).is_err());
    }
}
