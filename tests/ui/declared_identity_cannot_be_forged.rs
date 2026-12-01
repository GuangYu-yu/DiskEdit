// 声明身份只能由受控入口包装；字段私有，crate 外不能用裸字符串或指纹直接拼装。
use diskedit::app::decide::DeclaredIdentity;
use diskedit_core::fingerprint::Fingerprint;

fn main() {
    let _id = DeclaredIdentity(Fingerprint::declared("lab-disk"));
}
