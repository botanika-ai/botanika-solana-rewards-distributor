# Botanika Distributor

Chương trình Solana (Anchor 1.1.2) ở lớp base: giữ vault BONSAI, nhận epoch record từ ledger qua Magic Action, khoá phần thưởng đã claim rồi cho rút sau thời gian khoá.

- Crate: `programs/botanika_distributor`. ID devnet: `DxysPVgK223E1L4UA75DxtLmJ2MHMLDsMnTkAsib4yB9`.
- Chương trình `botanika_ledger` (repo `botanika-magicblock-contracts`) phụ thuộc crate này qua CPI và dùng chung hằng thời gian (epoch, grace, late window, lock). Ledger tham chiếu crate bằng path tới checkout cùng cấp. Trước khi chạy CI hoặc release, đổi sang git dependency ghim tag của repo này.
- Hằng `LEDGER` trong `src/lib.rs` phải bằng ID của `botanika_ledger`.
- Feature build: mặc định (epoch 1 giờ, grace 5 phút, nhận muộn 1 giờ, khoá 60 ngày), `devnet-pilot` (epoch 480 s, grace 30 s, nhận muộn 120 s, khoá 75 s), `local-short-window`, `local-short-lock` (chỉ cho validator local).
- Thiết kế và quy tắc chuỗi epoch: `docs/smart-contract-redesign-v2.md` (workspace gốc).

```bash
cargo check --all-targets
cargo test
cargo build-sbf --arch v3 --tools-version v1.57   # thêm --features devnet-pilot cho build pilot
```

Repo này thay thế hoàn toàn bản distributor cũ (ID `ABqbu…`, Merkle claim, `ClaimLock`), đã bị xoá.
