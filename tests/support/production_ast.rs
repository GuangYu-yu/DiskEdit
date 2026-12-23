//! 纯 AST 的生产代码视图：直接在 `syn` 树上剔除测试项，不做行/花括号文本切割。

use syn::Item;

/// 属性是否使所在 item 只在测试构建中编译（`#[test]` 类属性，或 `#[cfg(...)]` 谓词恒蕴含 `test`）。
///
/// `cfg` 顶层各析取支只要一支蕴含 `test` 即为测试项；`all(...)` 任一支蕴含 `test`
/// 即蕴含 `test`，`any(...)` 所有分支都蕴含 `test` 才蕴含 `test`（空列表恒假处理）；
/// `not(test)`、`not(...)` 与 `cfg_attr` 不满足蕴含关系，保留为生产视图的一部分。
pub fn is_test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if let Some(last) = attr.path().segments.last()
            && last.ident == "test"
        {
            return true;
        }
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let syn::Meta::List(list) = &attr.meta else {
            return false;
        };
        let Ok(metas) = parse_metas(list) else {
            return false;
        };
        metas.iter().any(meta_is_test_only)
    })
}

fn parse_metas(
    list: &syn::MetaList,
) -> syn::Result<syn::punctuated::Punctuated<syn::Meta, syn::Token![,]>> {
    syn::parse::Parser::parse2(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
        list.tokens.clone(),
    )
}

/// 谓词是否在所有非测试构建下都为假（即恒蕴含 `test` 配置）。
fn meta_is_test_only(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::List(list) if list.path.is_ident("test") => true,
        syn::Meta::List(list) if list.path.is_ident("all") => {
            let Ok(metas) = parse_metas(list) else {
                return false;
            };
            !metas.is_empty() && metas.iter().any(meta_is_test_only)
        }
        syn::Meta::List(list) if list.path.is_ident("any") => {
            let Ok(metas) = parse_metas(list) else {
                return false;
            };
            !metas.is_empty() && metas.iter().all(meta_is_test_only)
        }
        syn::Meta::List(_) | syn::Meta::NameValue(_) => false,
    }
}

fn filter_block_in_place(block: &mut syn::Block) {
    block
        .stmts
        .retain(|stmt| !matches!(stmt, syn::Stmt::Item(item) if is_test_only(item_attrs(item))));
    for stmt in &mut block.stmts {
        if let syn::Stmt::Item(item) = stmt {
            filter_item_in_place(item);
        }
    }
}

fn filter_item_in_place(item: &mut Item) {
    if let Some(mod_item) = as_mod_mut(item) {
        if let Some((_, items)) = &mut mod_item.content {
            filter_items_vec_in_place(items);
        }
    } else if let Some(fn_item) = as_fn_mut(item) {
        filter_block_in_place(&mut fn_item.block);
    } else if let Some(imp_item) = as_impl_mut(item) {
        imp_item.items.retain(|member| !impl_member_is_test(member));
        for member in &mut imp_item.items {
            if let syn::ImplItem::Fn(f) = member {
                filter_block_in_place(&mut f.block);
            }
        }
    } else if let Some(trait_item) = as_trait_mut(item) {
        trait_item
            .items
            .retain(|member| !trait_member_is_test(member));
        for member in &mut trait_item.items {
            if let syn::TraitItem::Fn(f) = member
                && let Some(default) = &mut f.default
            {
                filter_block_in_place(default);
            }
        }
    }
}

fn filter_items_vec_in_place(items: &mut Vec<Item>) {
    items.retain(|item| !is_test_only(item_attrs(item)));
    for item in items.iter_mut() {
        filter_item_in_place(item);
    }
}

fn impl_member_is_test(member: &syn::ImplItem) -> bool {
    if let syn::ImplItem::Fn(f) = member {
        is_test_only(&f.attrs)
    } else if let syn::ImplItem::Const(c) = member {
        is_test_only(&c.attrs)
    } else if let syn::ImplItem::Type(t) = member {
        is_test_only(&t.attrs)
    } else if let syn::ImplItem::Macro(m) = member {
        is_test_only(&m.attrs)
    } else {
        false
    }
}

fn trait_member_is_test(member: &syn::TraitItem) -> bool {
    if let syn::TraitItem::Fn(f) = member {
        is_test_only(&f.attrs)
    } else if let syn::TraitItem::Const(c) = member {
        is_test_only(&c.attrs)
    } else if let syn::TraitItem::Type(t) = member {
        is_test_only(&t.attrs)
    } else if let syn::TraitItem::Macro(m) = member {
        is_test_only(&m.attrs)
    } else {
        false
    }
}

fn as_mod_mut(item: &mut Item) -> Option<&mut syn::ItemMod> {
    if let Item::Mod(m) = item {
        Some(m)
    } else {
        None
    }
}

fn as_fn_mut(item: &mut Item) -> Option<&mut syn::ItemFn> {
    if let Item::Fn(f) = item {
        Some(f)
    } else {
        None
    }
}

fn as_impl_mut(item: &mut Item) -> Option<&mut syn::ItemImpl> {
    if let Item::Impl(i) = item {
        Some(i)
    } else {
        None
    }
}

fn as_trait_mut(item: &mut Item) -> Option<&mut syn::ItemTrait> {
    if let Item::Trait(t) = item {
        Some(t)
    } else {
        None
    }
}

fn item_attrs(item: &Item) -> &[syn::Attribute] {
    if let Item::Const(i) = item {
        &i.attrs
    } else if let Item::Enum(i) = item {
        &i.attrs
    } else if let Item::ExternCrate(i) = item {
        &i.attrs
    } else if let Item::Fn(i) = item {
        &i.attrs
    } else if let Item::ForeignMod(i) = item {
        &i.attrs
    } else if let Item::Impl(i) = item {
        &i.attrs
    } else if let Item::Macro(i) = item {
        &i.attrs
    } else if let Item::Mod(i) = item {
        &i.attrs
    } else if let Item::Static(i) = item {
        &i.attrs
    } else if let Item::Struct(i) = item {
        &i.attrs
    } else if let Item::Trait(i) = item {
        &i.attrs
    } else if let Item::TraitAlias(i) = item {
        &i.attrs
    } else if let Item::Type(i) = item {
        &i.attrs
    } else if let Item::Union(i) = item {
        &i.attrs
    } else if let Item::Use(i) = item {
        &i.attrs
    } else {
        &[]
    }
}

/// 解析完整源码为 AST 并剔除测试项；不通过任何字符串 `split` 截断文件。
///
/// 内联模块与函数块内的局部 item 同步递归过滤，因此 `#[cfg(test)]` 项后面出现的
/// 生产项仍然保留且被扫描，测试项内部的内容不会被当作生产项。
pub fn production_ast(source: &str) -> syn::File {
    let mut file = syn::parse_file(source).expect("源码应可解析为完整 syn::File");
    filter_items_vec_in_place(&mut file.items);
    file
}
