//! Schätzt den Gesangseinsatz für Dateien wie im Sendeablauf (48 kHz) und nennt den Grund,
//! wenn es keinen Wert gibt. Aufruf: `cargo run --release -p woa-radio --example ramp_probe -- <dateien>`

fn main() {
    let rate = woa_radio::audio::ESTIMATE_RATE;
    for p in std::env::args().skip(1) {
        let path = std::path::Path::new(&p);
        match woa_radio::audio::load_stereo(path, rate) {
            Ok(s) => {
                let r = woa_dsp::analysis::vocal::estimate_vocal_start(&s.left, &s.right, rate);
                match r {
                    Ok(t) => println!("{t:.1}\t{p}"),
                    Err(e) => println!("-{}\t{p}", e.code()),
                }
            }
            Err(e) => println!("-load\t{p}\t{e}"),
        }
    }
}
