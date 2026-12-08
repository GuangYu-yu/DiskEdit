// CleanupPermit 只能由恢复器在证明记录可清理后签发；调用方不能伪造它绕过判据。
use diskedit_core::record::CleanupPermit;

fn main() {
    let _permit = CleanupPermit(());
}
