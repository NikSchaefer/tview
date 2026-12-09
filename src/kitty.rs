//! Kitty graphics protocol commands. Every command carries `q=2` so the terminal never replies.

use std::io::{self, Write};

/// Upload zlib-compressed RGBA as image `id`, split into protocol-sized chunks.
pub(crate) fn transmit(out: &mut impl Write, id: u32, width: u32, height: u32, payload: &[u8]) -> io::Result<()> {
    let chunks: Vec<&[u8]> = payload.chunks(4096).collect();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            write!(out, "\x1b_Ga=t,f=32,o=z,s={width},v={height},i={id},q=2,m={more};")?;
        } else {
            write!(out, "\x1b_Gm={more};")?;
        }
        out.write_all(chunk)?;
        write!(out, "\x1b\\")?;
    }
    Ok(())
}

/// Show pixel rows `src_y..src_y + src_h` of image `id` at the cursor, scaled into `cols` x `rows` cells.
pub(crate) fn place(out: &mut impl Write, id: u32, src_y: i64, src_w: u32, src_h: i64, cols: u32, rows: i64) -> io::Result<()> {
    write!(out, "\x1b_Ga=p,i={id},p=1,x=0,y={src_y},w={src_w},h={src_h},c={cols},r={rows},C=1,q=2\x1b\\")
}

/// Take image `id` off the screen but keep its data in the terminal.
pub(crate) fn unplace(out: &mut impl Write, id: u32) -> io::Result<()> {
    write!(out, "\x1b_Ga=d,d=i,i={id},q=2\x1b\\")
}

/// Take image `id` off the screen and free its data.
pub(crate) fn free(out: &mut impl Write, id: u32) -> io::Result<()> {
    write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

/// Remove every image and free all data.
pub(crate) fn free_all(out: &mut impl Write) -> io::Result<()> {
    write!(out, "\x1b_Ga=d,d=A,q=2\x1b\\")
}
