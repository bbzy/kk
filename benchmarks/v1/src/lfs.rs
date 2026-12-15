use sha2::{Digest, Sha256};

pub const COUNT: usize = 200_000;
pub const MODULES: usize = 128;
pub const ATTR: &str = "*.bin filter=lfs diff=lfs merge=lfs -text\n";

pub fn module_path(i: usize) -> String {
    format!("modules/child{i:03}")
}

// The index is global. 100k root, 80k direct and 20k nested files.
pub fn owner(id: usize) -> String {
    match id {
        0..100_000 => "parent".to_owned(),
        100_000..180_000 => format!("child{:03}", (id - 100_000) % MODULES),
        _ => format!("leaf{:03}", (id - 180_000) % MODULES),
    }
}

pub fn placement(id: usize) -> String {
    match id {
        0..100_000 => String::new(),
        100_000..180_000 => format!("{}/", module_path((id - 100_000) % MODULES)),
        _ => format!("{}/nested/", module_path((id - 180_000) % MODULES)),
    }
}

pub fn path(id: usize) -> String {
    format!("assets/{:03}/{id:06}.bin", id / 1000)
}

pub fn size(id: usize) -> usize {
    // 200 groups of 167772 KiB, plus 32 KiB of rounding remainder.
    1024 * match id % 1000 {
        0 => 32 * 1024,
        1..=100 => 1024,
        101 => 276 + usize::from(id < 32_000),
        _ => 36,
    }
}

pub fn present(id: usize) -> bool {
    !(id + id / 1000).is_multiple_of(5)
}

pub fn bytes(id: usize, version: u64) -> Vec<u8> {
    // 20 ordinary-sized duplicates per group. The original and each
    // duplicate always belong to the same cache-presence class.
    let seed = if version == 0 && (220..240).contains(&(id % 1000)) {
        id - 20
    } else {
        id
    };
    let mut x = 0xb6d0_5e65_1215_0001 ^ (seed as u64) ^ (version << 32);
    let mut buf = vec![0; size(id)];
    for word in buf.as_chunks_mut::<8>().0 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        word.copy_from_slice(&x.to_le_bytes());
    }
    buf
}

pub fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

pub fn pointer(hash: &str, length: usize) -> String {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{hash}\nsize {length}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distribution() {
        assert_eq!(
            digest(&bytes(1, 0)),
            "e61ce6a4ae08362ca540ce809d83bb976e558919234a0c3b9228db4d229258fd"
        );
        let ids = 0..COUNT;
        assert_eq!(ids.clone().map(size).sum::<usize>(), 32usize << 30);
        assert_eq!(ids.clone().filter(|&i| present(i)).count(), 160_000);
        assert_eq!(
            ids.clone().filter(|&i| owner(i) == "parent").count(),
            100_000
        );
        assert_eq!(
            ids.clone()
                .filter(|&i| placement(i).contains("nested"))
                .count(),
            20_000
        );
        assert_eq!(bytes(220, 0), bytes(200, 0));
        assert_ne!(bytes(220, 1), bytes(200, 0));
        assert_ne!(owner(100_000), owner(180_000));
    }
}
