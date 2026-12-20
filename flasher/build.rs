use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-env-changed=XI_CAST_ELF");
    println!("cargo:rerun-if-env-changed=XI_CAST_PARTITIONS");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let elf_path = env::var("XI_CAST_ELF")
        .map(PathBuf::from)
        .unwrap_or_else(|_| manifest_dir.join("../firmware/target/xtensa-esp32s3-none-elf/release/xi_cast"));
    let part_path = env::var("XI_CAST_PARTITIONS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| manifest_dir.join("../firmware/partitions.csv"));

    println!("cargo:rerun-if-changed={}", elf_path.display());
    println!("cargo:rerun-if-changed={}", part_path.display());

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let out_elf = out_dir.join("xi_cast.elf");
    let out_part = out_dir.join("partitions.csv");

    if !elf_path.is_file() {
        panic!(
            "未找到固件 ELF 文件: {}。\n请先构建 firmware 或设置环境变量 XI_CAST_ELF。",
            elf_path.display()
        );
    }
    if !part_path.is_file() {
        panic!(
            "未找到分区表文件: {}。\n请检查 firmware/partitions.csv 或设置环境变量 XI_CAST_PARTITIONS。",
            part_path.display()
        );
    }

    fs::copy(&elf_path, &out_elf).expect("复制 xi_cast.elf 到 OUT_DIR 失败");
    fs::copy(&part_path, &out_part).expect("复制 partitions.csv 到 OUT_DIR 失败");
}
