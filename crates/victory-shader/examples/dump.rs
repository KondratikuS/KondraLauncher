//! Prints a console shader from a run's `known-shaders.bin` (the pipeline
//! book): its program's stage, root layout, resources and GFX10 code.
//!
//!     cargo run --example dump -p victory-shader -- <known-shaders.bin> <16-hex hash>

use victory_shader::{Container, FourCC};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, book, want] = &args[..] else {
        eprintln!("usage: dump <known-shaders.bin> <16-hex hash>");
        std::process::exit(2);
    };
    let bytes = std::fs::read(book).expect("read the book");
    let mut at = 0;
    while at + 37 <= bytes.len() {
        let hash = &bytes[at + 1..at + 33];
        let len = u32::from_le_bytes(bytes[at + 33..at + 37].try_into().unwrap()) as usize;
        let container = &bytes[at + 37..at + 37 + len];
        at += 37 + len;
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        if !hex.starts_with(want.as_str()) {
            continue;
        }
        match victory_shader::emit::translate(container) {
            Ok(h) => {
                for (n, w) in h.samplers.iter().enumerate() {
                    println!("translated sampler s{n}: {w:08x?}");
                }
                for s in &h.static_samplers {
                    println!("static sampler {s:?}");
                }
            }
            Err(e) => println!("translation: {e}"),
        }
        let c = Container::parse(container).expect("container");
        let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)).expect("program part");
        for p in victory_shader::native_programs(part.data).expect("programs") {
            println!("stage {:?} wave64 {} vgprs {}", p.stage, p.wave64, p.vgprs);
            for r in &p.layout {
                println!("root {r:?}");
            }
            for u in &p.used {
                println!("used {u:?}");
            }
            for i in victory_shader::gfx10::decode(&p.code).expect("decode") {
                println!("{:5x}: {}", i.offset, i.text(p.wave64));
            }
        }
        return;
    }
    eprintln!("not in the book");
}
