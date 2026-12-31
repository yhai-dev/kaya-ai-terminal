use std::os::unix::fs::PermissionsExt;

use sha2::{Digest, Sha256};

use super::*;

fn reference_sha256(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

#[test]
fn hardware_sha256_reader_matches_reference_sha2_digest() {
    let payload: Vec<u8> = (0..(512 * 1024 + 137)).map(|i| (i % 251) as u8).collect();
    let expected = reference_sha256(&payload);
    let mut cursor = std::io::Cursor::new(&payload);
    let actual = sha256_reader(&mut cursor).expect("ring hardware sha256 must succeed");
    assert_eq!(actual, expected);
}

#[test]
fn stage_matching_source_computes_single_pass_hash_and_rejects_replaced_or_mutated_source() {
    let tmp = tempfile::tempdir().unwrap();
    let stage_parent = tmp.path().join("exec-stage");
    let src = tmp.path().join("codex-bin");
    let payload = b"#!/bin/sh\necho single-pass-v1\n";
    std::fs::write(&src, payload).unwrap();
    let expected_hash = reference_sha256(payload);

    let meta = std::fs::symlink_metadata(&src).unwrap();
    let source_id = SourceFileIdentity::from_metadata(&meta).expect("regular file identity");

    let staged =
        stage_verified_executable_matching_source(&src, &stage_parent, "codex", source_id, None)
            .expect("matching source identity must stage in a single hash pass");
    assert_eq!(staged.sha256(), expected_hash);
    staged.verify_unchanged().unwrap();
    drop(staged);

    // 命中禁用摘要仍须 fail-closed 并清理暂存目录。
    assert_eq!(
        stage_verified_executable_matching_source(
            &src,
            &stage_parent,
            "codex",
            source_id,
            Some(&expected_hash),
        )
        .err(),
        Some(StageExecError::StockBinaryForbidden)
    );
    assert_eq!(std::fs::read_dir(&stage_parent).unwrap().count(), 0);

    // 源路径替换为不同内容或新 inode（即便内容与摘要相同）必须被拒绝。
    let replacement = tmp.path().join("codex-bin-next");
    std::fs::write(&replacement, payload).unwrap();
    std::fs::rename(&replacement, &src).unwrap();
    assert_eq!(
        stage_verified_executable_matching_source(&src, &stage_parent, "codex", source_id, None)
            .err(),
        Some(StageExecError::Tampered)
    );
    assert_eq!(std::fs::read_dir(&stage_parent).unwrap().count(), 0);

    // 刷新身份后若出现硬链接或符号链接仍严格拒绝。
    let fresh_id =
        SourceFileIdentity::from_metadata(&std::fs::symlink_metadata(&src).unwrap()).unwrap();
    let sym = tmp.path().join("codex-sym");
    std::os::unix::fs::symlink(&src, &sym).unwrap();
    assert_eq!(
        stage_verified_executable_matching_source(&sym, &stage_parent, "codex", fresh_id, None)
            .err(),
        Some(StageExecError::SourceMissing)
    );

    let hard = tmp.path().join("codex-hard");
    std::fs::hard_link(&src, &hard).unwrap();
    assert_eq!(
        stage_verified_executable_matching_source(&src, &stage_parent, "codex", fresh_id, None)
            .err(),
        Some(StageExecError::HardlinkRejected)
    );
    std::fs::remove_file(&hard).unwrap();

    // 源原地改写（size/mtime/ctime 变化）同样被拒绝。
    let mutated_id =
        SourceFileIdentity::from_metadata(&std::fs::symlink_metadata(&src).unwrap()).unwrap();
    std::fs::write(&src, b"#!/bin/sh\necho mutated-longer-payload\n").unwrap();
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        stage_verified_executable_matching_source(&src, &stage_parent, "codex", mutated_id, None)
            .err(),
        Some(StageExecError::Tampered)
    );
    assert_eq!(std::fs::read_dir(&stage_parent).unwrap().count(), 0);
}

#[test]
fn stage_matching_source_rejects_equal_length_staged_bin_swap_between_clone_and_open() {
    // [B1] 确定性回归测试：在克隆完成至首次 openat("bin") 之间以等长不同内容替换暂存 bin，
    // 必须被密封后逐字节一致性核验拒绝，且彻底清理暂存目录。
    let tmp = tempfile::tempdir().unwrap();
    let stage_parent = tmp.path().join("exec-stage");
    let src = tmp.path().join("codex-bin");
    let original = b"#!/bin/sh\necho TRUSTED_ORIGINAL_PAYLOAD_01\n";
    let swapped = b"#!/bin/sh\necho SWAPPED_ATTACKER_PAYLOAD_99\n";
    assert_eq!(original.len(), swapped.len());
    std::fs::write(&src, original).unwrap();
    let source_id =
        SourceFileIdentity::from_metadata(&std::fs::symlink_metadata(&src).unwrap()).unwrap();

    let res = stage_verified_executable_matching_source_with_hook(
        &src,
        &stage_parent,
        "codex",
        source_id,
        None,
        |stage_dir| {
            let staged_bin = stage_dir.join("bin");
            std::fs::remove_file(&staged_bin).expect("unlink cloned bin in 0o700 window");
            std::fs::write(&staged_bin, swapped).expect("write equal-length swapped bin");
            std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        },
    );
    assert_eq!(res.err(), Some(StageExecError::Tampered));
    assert_eq!(std::fs::read_dir(&stage_parent).unwrap().count(), 0);
}

#[test]
fn stage_matching_source_rejects_in_place_source_mutation_during_clone_window() {
    // [B2] 确定性回归测试：首次源身份检查通过并克隆后、克隆后复核前原地改写源文件
    // （写入完全相同字节仅改变 mtime/ctime，确保单靠字节比对无法命中，必须依赖克隆后 fstat 复核）。
    let tmp = tempfile::tempdir().unwrap();
    let stage_parent = tmp.path().join("exec-stage");
    let src = tmp.path().join("codex-bin");
    let payload = b"#!/bin/sh\necho identical-bytes-different-ctime\n";
    std::fs::write(&src, payload).unwrap();
    let source_id =
        SourceFileIdentity::from_metadata(&std::fs::symlink_metadata(&src).unwrap()).unwrap();

    let src_for_hook = src.clone();
    let res = stage_verified_executable_matching_source_with_hook(
        &src,
        &stage_parent,
        "codex",
        source_id,
        None,
        move |_| {
            use std::io::Write as _;
            std::thread::sleep(std::time::Duration::from_millis(20));
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .open(&src_for_hook)
                .expect("reopen source for in-place write");
            f.write_all(payload).expect("in-place write same bytes");
            f.sync_all().expect("sync in-place write");
        },
    );
    assert_eq!(res.err(), Some(StageExecError::Tampered));
    assert_eq!(std::fs::read_dir(&stage_parent).unwrap().count(), 0);
}
