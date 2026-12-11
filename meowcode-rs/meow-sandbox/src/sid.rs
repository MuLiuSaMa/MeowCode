//! `src/agent/sandbox/windows/sid.ts`：确定性能力 SID（`S-1-4-x-y`）。
//!
//! 同一工作区跨会话/重启派生同一身份，工作区 ACE 只需传播一次；
//! 后续 provision 靠精确 ACE 跳过。SID 里的两个子权限域来自 SHA-256 摘要的前 8 字节，
//! 因此必须与 Node 逐字节一致——否则已经写进 DACL 的 ACE 就对不上新令牌。

use crate::sha256::{digest, read_u32_le};

/// 2^30 - 1：`digest % (2**30 - 1) + 1`，保证子权限域落在合法范围且不为 0。
const SUB_AUTHORITY_MODULUS: u32 = (1 << 30) - 1;

fn sub_authorities(digest: &[u8; 32]) -> (u32, u32) {
    let first = (read_u32_le(digest, 0) % SUB_AUTHORITY_MODULUS) + 1;
    let second = (read_u32_le(digest, 4) % SUB_AUTHORITY_MODULUS) + 1;
    (first, second)
}

/// `workspaceWriteSid(workspaceRoot)`
pub fn workspace_write_sid(workspace_root: &str) -> String {
    let digest = digest(workspace_root.as_bytes());
    let (first, second) = sub_authorities(&digest);
    format!("S-1-4-{first}-{second}")
}

/// `tempWriteSid(tempDir)`：固定第三子权限域，和所有 workspace SID 不相交。
pub fn temp_write_sid(temp_dir: &str) -> String {
    let mut seed = b"temp\0".to_vec();
    seed.extend_from_slice(temp_dir.as_bytes());
    let digest = digest(&seed);
    let (first, second) = sub_authorities(&digest);
    format!("S-1-4-{first}-{second}-1")
}

/// `canonicalizeExistingPath(target)`：`realpathSync.native` 的等价实现。
///
/// Windows 上必须用 native realpath：不同别名/大小写拼写要收敛到同一个 SID。
pub fn canonicalize_existing_path(target: &str) -> std::io::Result<String> {
    let canonical = std::fs::canonicalize(target)?;
    Ok(strip_verbatim_prefix(&canonical.to_string_lossy()))
}

/// `std::fs::canonicalize` 在 Windows 上会返回 `\\?\D:\...` 长路径前缀；
/// Node 的 `realpathSync.native` 不带它，而 SID 派生与 `--workspace` 传递都要用裸路径。
fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    path.strip_prefix(r"\\?\").unwrap_or(path).to_string()
}
