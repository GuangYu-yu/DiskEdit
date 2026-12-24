//! 临时 loop 绑定与解绑的所有权、显式释放与失败报告契约。

use std::path::Path;

use syn::visit::Visit;
use syn::{Expr, ExprLit, Item, Lit, Member, Visibility};

fn read_source(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()))
}

fn parse_source(relative: &str) -> syn::File {
    let source = read_source(relative);
    syn::parse_file(&source)
        .unwrap_or_else(|error| panic!("{relative} must parse as Rust: {error}"))
}

fn inherent_impl<'a>(file: &'a syn::File, type_name: &str) -> &'a syn::ItemImpl {
    file.items
        .iter()
        .find_map(|item| {
            if let Item::Impl(item) = item
                && item.trait_.is_none()
                && path_ends_with(item.self_ty.as_ref(), type_name)
            {
                Some(item)
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("missing inherent impl for {type_name}"))
}

fn trait_impl<'a>(
    file: &'a syn::File,
    trait_name: &str,
    type_name: &str,
) -> Option<&'a syn::ItemImpl> {
    file.items.iter().find_map(|item| {
        if let Item::Impl(item) = item
            && item
                .trait_
                .as_ref()
                .is_some_and(|(_, path, _)| syn_path_ends_with(path, trait_name))
            && path_ends_with(item.self_ty.as_ref(), type_name)
        {
            Some(item)
        } else {
            None
        }
    })
}

fn syn_path_ends_with(path: &syn::Path, name: &str) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| segment.ident == name)
}

fn path_ends_with(ty: &syn::Type, name: &str) -> bool {
    let syn::Type::Path(path) = ty else {
        return false;
    };
    path.path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == name)
}

fn type_path_last_ident(ty: &syn::Type) -> Option<String> {
    if let syn::Type::Path(path) = ty {
        path.path.segments.last().map(|s| s.ident.to_string())
    } else {
        None
    }
}

fn impl_method<'a>(item: &'a syn::ItemImpl, name: &str) -> &'a syn::ImplItemFn {
    item.items
        .iter()
        .find_map(|member| {
            if let syn::ImplItem::Fn(method) = member
                && method.sig.ident == name
            {
                Some(method)
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("missing method {name}"))
}

fn bool_literal(expr: &Expr) -> Option<bool> {
    if let Expr::Lit(ExprLit {
        lit: Lit::Bool(value),
        ..
    }) = expr
    {
        Some(value.value)
    } else {
        None
    }
}

#[derive(Default)]
struct ArmedFieldFacts {
    struct_sets_false: bool,
    struct_sets_true: bool,
    assigns_false: bool,
    reads_armed_field: bool,
}

impl<'ast> Visit<'ast> for ArmedFieldFacts {
    fn visit_expr_struct(&mut self, node: &'ast syn::ExprStruct) {
        for field in &node.fields {
            if matches!(&field.member, Member::Named(ident) if ident == "armed") {
                match bool_literal(&field.expr) {
                    Some(false) => self.struct_sets_false = true,
                    Some(true) => self.struct_sets_true = true,
                    None => {}
                }
            }
        }
        syn::visit::visit_expr_struct(self, node);
    }

    fn visit_expr_assign(&mut self, node: &'ast syn::ExprAssign) {
        if let Expr::Field(left) = node.left.as_ref()
            && matches!(&left.member, Member::Named(ident) if ident == "armed")
            && bool_literal(&node.right) == Some(false)
        {
            self.assigns_false = true;
        }
        syn::visit::visit_expr_assign(self, node);
    }

    fn visit_expr_field(&mut self, node: &'ast syn::ExprField) {
        if matches!(&node.member, Member::Named(ident) if ident == "armed") {
            self.reads_armed_field = true;
        }
        syn::visit::visit_expr_field(self, node);
    }
}

fn field_facts(block: &syn::Block) -> ArmedFieldFacts {
    let mut facts = ArmedFieldFacts::default();
    facts.visit_block(block);
    facts
}

#[derive(Default)]
struct CallFacts {
    disarm_calls: usize,
    detach_helper_calls: usize,
    process_launcher_uses: usize,
    unwrap_or_else_calls: usize,
    locate_uses: usize,
}

impl<'ast> Visit<'ast> for CallFacts {
    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if node.method == "disarm" {
            self.disarm_calls += 1;
        }
        if node.method == "unwrap_or_else" {
            self.unwrap_or_else_calls += 1;
        }
        syn::visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let Expr::Path(path) = node.func.as_ref() {
            for segment in &path.path.segments {
                if segment.ident == "detach_loop_device" {
                    self.detach_helper_calls += 1;
                }
            }
        }
        syn::visit::visit_expr_call(self, node);
    }

    fn visit_path_segment(&mut self, node: &'ast syn::PathSegment) {
        if node.ident == "ProcessLauncher" || node.ident == "Command" {
            self.process_launcher_uses += 1;
        }
        if node.ident == "locate" {
            self.locate_uses += 1;
        }
        syn::visit::visit_path_segment(self, node);
    }
}

fn call_facts(block: &syn::Block) -> CallFacts {
    let mut facts = CallFacts::default();
    facts.visit_block(block);
    facts
}

#[test]
fn loop_binding_is_unarmed_from_public_new_and_released_through_port() {
    let platform_file = parse_source("src/platform/mod.rs");
    let linux_file = parse_source("src/platform/linux/mount.rs");

    let binding_struct = platform_file
        .items
        .iter()
        .find_map(|item| {
            if let Item::Struct(item) = item
                && item.ident == "LoopBinding"
            {
                Some(item)
            } else {
                None
            }
        })
        .expect("LoopBinding struct must exist in platform/mod.rs");
    let armed_field = binding_struct
        .fields
        .iter()
        .find(|field| field.ident.as_ref().is_some_and(|ident| ident == "armed"))
        .expect("LoopBinding must carry an armed field");
    assert!(
        matches!(armed_field.vis, Visibility::Inherited),
        "LoopBinding.armed must be private"
    );
    assert_eq!(
        type_path_last_ident(&armed_field.ty).as_deref(),
        Some("bool"),
        "LoopBinding.armed must be a bool"
    );

    let inherent = inherent_impl(&platform_file, "LoopBinding");
    let new_method = impl_method(inherent, "new");
    assert!(
        matches!(new_method.vis, Visibility::Public(_)),
        "LoopBinding::new stays public for fixtures and test doubles"
    );
    let new_facts = field_facts(&new_method.block);
    assert!(
        new_facts.struct_sets_false && !new_facts.struct_sets_true && !new_facts.assigns_false,
        "LoopBinding::new must construct an unarmed binding (armed: false)"
    );

    let bound = inherent.items.iter().find_map(|member| {
        if let syn::ImplItem::Fn(method) = member
            && matches!(method.vis, Visibility::Restricted(_))
            && field_facts(&method.block).struct_sets_true
        {
            Some(method)
        } else {
            None
        }
    });
    assert!(
        bound.is_some(),
        "LoopBinding needs a crate-internal constructor that sets armed: true"
    );

    let disarm = impl_method(inherent, "disarm");
    assert!(
        field_facts(&disarm.block).assigns_false,
        "disarm must set self.armed = false"
    );

    let platform_drop = trait_impl(&platform_file, "Drop", "LoopBinding")
        .expect("LoopBinding Drop must be defined once in platform/mod.rs");
    let drop_method = impl_method(platform_drop, "drop");
    assert!(
        field_facts(&drop_method.block).reads_armed_field,
        "Drop must only detach armed bindings"
    );
    assert!(
        trait_impl(&linux_file, "Drop", "LoopBinding").is_none(),
        "linux/mount.rs must not carry a second Drop implementation"
    );

    let mount_trait = platform_file
        .items
        .iter()
        .find_map(|item| {
            if let Item::Trait(item) = item
                && item.ident == "MountControl"
            {
                Some(item)
            } else {
                None
            }
        })
        .expect("MountControl trait must exist");
    let release_item = mount_trait
        .items
        .iter()
        .find_map(|item| {
            if let syn::TraitItem::Fn(method) = item
                && method.sig.ident == "release_loop"
            {
                Some(method)
            } else {
                None
            }
        })
        .expect("MountControl must declare release_loop");
    assert!(
        release_item.default.is_none(),
        "release_loop must be implemented explicitly by every backend (no trait default)"
    );
    assert_eq!(
        release_item.sig.inputs.len(),
        2,
        "release_loop takes &self and one binding"
    );
    assert!(
        matches!(
            release_item.sig.inputs.first(),
            Some(syn::FnArg::Receiver(_))
        ),
        "release_loop first parameter must be &self"
    );
    match release_item.sig.inputs.get(1) {
        Some(syn::FnArg::Typed(pat)) => {
            assert_eq!(
                type_path_last_ident(&pat.ty).as_deref(),
                Some("LoopBinding")
            );
        }
        _ => panic!("release_loop second parameter must be typed LoopBinding"),
    }
}

#[test]
fn loop_detach_uses_trusted_lookup_and_single_outcome_mapper() {
    let platform_file = parse_source("src/platform/mod.rs");
    let linux_file = parse_source("src/platform/linux/mount.rs");

    let detach_outcome = platform_file
        .items
        .iter()
        .find_map(|item| {
            if let Item::Fn(item) = item
                && item.sig.ident == "detach_outcome"
            {
                Some(item)
            } else {
                None
            }
        })
        .expect("platform/mod.rs must define pure detach_outcome mapper");
    let outcome_calls = call_facts(&detach_outcome.block);
    assert_eq!(
        outcome_calls.process_launcher_uses, 0,
        "detach_outcome must be pure and never launch a process"
    );

    let detach_helper = linux_file
        .items
        .iter()
        .find_map(|item| {
            if let Item::Fn(item) = item
                && item.sig.ident == "detach_loop_device"
            {
                Some(item)
            } else {
                None
            }
        })
        .expect("linux/mount.rs must define the single detach execution helper");
    let helper_calls = call_facts(&detach_helper.block);
    assert_eq!(
        helper_calls.unwrap_or_else_calls, 0,
        "detach helper must not fall back to an untrusted program name"
    );
    assert!(
        helper_calls.locate_uses >= 1,
        "detach helper must resolve the executable through trusted locate"
    );

    let linux_mount = trait_impl(&linux_file, "MountControl", "LinuxPlatform")
        .expect("LinuxPlatform MountControl impl must exist");
    let release_method = impl_method(linux_mount, "release_loop");
    let release_calls = call_facts(&release_method.block);
    assert_eq!(
        release_calls.disarm_calls, 1,
        "Linux release_loop must disarm the binding before detaching"
    );
    assert_eq!(
        release_calls.detach_helper_calls, 1,
        "Linux release_loop must delegate to the shared detach helper exactly once"
    );
    assert_eq!(
        release_calls.process_launcher_uses, 0,
        "Linux release_loop must not build a second ProcessLauncher command"
    );
    assert_eq!(
        release_calls.unwrap_or_else_calls, 0,
        "Linux release_loop must not fall back to an untrusted program name"
    );
}

mod behavior {
    use std::collections::{BTreeMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use diskedit::app::decide::report_value::{CheckQuery, CheckTarget};
    use diskedit::app::decide::{
        GeometryExpectation, OccupancyScope, OccupancySnapshot, Plan, Step, StepKind, WriteContext,
        confirm,
    };
    use diskedit::app::execute::ExecutionState;
    use diskedit::app::execute::diagnose::{self, DiagnoseResult};
    use diskedit::app::report::{exit, json};
    use diskedit::platform::{
        DeviceMatch, Launched, LoopBindOutcome, LoopBinding, MountControl, MountFacts, Occupancy,
        OccupancyRequest, PartitionMount, Platform, PlatformError, PlatformResult, PlatformRole,
        RecordEntry, StateLock, TargetHandle, TargetIo, TargetKind, ToolOutcome, ToolRun,
        ToolRunner,
    };
    use diskedit_core::fingerprint::Fingerprint;
    use diskedit_core::fs::{ContentKind, FsKind, MkfsKind, Program, ProgramKind};
    use diskedit_core::region::Region;
    use diskedit_core::table::TableSnapshot;

    const IDENTITY: Fingerprint = Fingerprint::strong([0x42; 32]);
    const LOOP_NODE: &str = "/dev/loop-test";

    struct HostLock;
    impl StateLock for HostLock {}

    struct HostHandle {
        bytes: Arc<Mutex<Vec<u8>>>,
        kind: TargetKind,
        identity: Fingerprint,
    }

    impl TargetHandle for HostHandle {
        fn path(&self) -> &Path {
            Path::new("memory-target")
        }

        fn len(&self) -> u64 {
            self.bytes.lock().unwrap().len() as u64
        }

        fn kind(&self) -> TargetKind {
            self.kind
        }

        fn identity(&self) -> PlatformResult<Fingerprint> {
            Ok(self.identity)
        }

        fn sector_size(&self) -> Option<u64> {
            Some(512)
        }

        fn block_device_number(&self) -> Option<u64> {
            None
        }

        fn raw_fd(&self) -> Option<i32> {
            None
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
            let bytes = self.bytes.lock().unwrap();
            let start = offset as usize;
            if start >= bytes.len() {
                return Ok(0);
            }
            let len = buf.len().min(bytes.len() - start);
            buf[..len].copy_from_slice(&bytes[start..start + len]);
            Ok(len)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> PlatformResult<usize> {
            let mut bytes = self.bytes.lock().unwrap();
            let start = offset as usize;
            let end = start
                .checked_add(buf.len())
                .ok_or_else(|| PlatformError::parse("write range overflows"))?;
            if end > bytes.len() {
                return Err(PlatformError::parse("write past the target"));
            }
            bytes[start..end].copy_from_slice(buf);
            Ok(buf.len())
        }

        fn barrier(&mut self) -> PlatformResult<()> {
            Ok(())
        }

        fn refresh_partitions(&mut self) -> PlatformResult<()> {
            Ok(())
        }
    }

    /// 内存宿主：所有工具与 loop 结局由脚本提供，`release_loop` 记录真实端口调用次数。
    struct LoopHost {
        bytes: Arc<Mutex<Vec<u8>>>,
        files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
        loop_replies: Mutex<VecDeque<Launched<LoopBindOutcome>>>,
        tool_replies: Mutex<VecDeque<ToolRun>>,
        tool_calls: Mutex<Vec<Program>>,
        verify_loop_error: bool,
        fail_loop_release: bool,
        loop_release_calls: AtomicUsize,
    }

    impl LoopHost {
        fn with_bytes(bytes: Vec<u8>) -> Self {
            Self {
                bytes: Arc::new(Mutex::new(bytes)),
                files: Mutex::new(BTreeMap::new()),
                loop_replies: Mutex::new(VecDeque::new()),
                tool_replies: Mutex::new(VecDeque::new()),
                tool_calls: Mutex::new(Vec::new()),
                verify_loop_error: false,
                fail_loop_release: false,
                loop_release_calls: AtomicUsize::new(0),
            }
        }

        fn with_scripted_loop(self) -> Self {
            self.loop_replies
                .lock()
                .unwrap()
                .push_back(Launched::Started(LoopBindOutcome::Bound(LoopBinding::new(
                    PathBuf::from(LOOP_NODE),
                ))));
            self
        }

        fn push_tool(&self, outcome: ToolOutcome, stdout: &str) {
            self.tool_replies.lock().unwrap().push_back(ToolRun {
                outcome,
                stdout: stdout.to_owned(),
                stderr: String::new(),
            });
        }

        fn record_count(&self) -> usize {
            self.files.lock().unwrap().len()
        }

        fn release_calls(&self) -> usize {
            self.loop_release_calls.load(Ordering::SeqCst)
        }

        fn handle(&self) -> Box<dyn TargetHandle> {
            Box::new(HostHandle {
                bytes: Arc::clone(&self.bytes),
                kind: TargetKind::File,
                identity: IDENTITY,
            })
        }
    }

    impl PlatformRole for LoopHost {}

    impl Platform for LoopHost {}

    impl diskedit::platform::RecordStore for LoopHost {
        fn state_root(&self) -> Option<PathBuf> {
            Some(PathBuf::from("/state"))
        }

        fn is_directory(&self, _path: &Path) -> bool {
            true
        }

        fn list_record_entries(
            &self,
            _root: &Path,
            _name: &str,
        ) -> PlatformResult<diskedit::platform::RecordListing> {
            Ok(Vec::new().into())
        }

        fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
            Ok(match self.files.lock().unwrap().get(path) {
                Some(bytes) => RecordEntry::Contents(bytes.clone()),
                None => RecordEntry::Absent,
            })
        }

        fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
            self.files
                .lock()
                .unwrap()
                .insert(path.to_path_buf(), bytes.to_vec());
            Ok(())
        }

        fn create_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
            if self.files.lock().unwrap().contains_key(path) {
                return Err(PlatformError::parse("record already exists"));
            }
            self.write_record(path, bytes)
        }

        fn remove_record(&self, path: &Path) -> PlatformResult<()> {
            self.files.lock().unwrap().remove(path);
            Ok(())
        }

        fn rename_record(&self, from: &Path, to: &Path) -> PlatformResult<()> {
            let mut files = self.files.lock().unwrap();
            if let Some(bytes) = files.remove(from) {
                files.insert(to.to_path_buf(), bytes);
            }
            Ok(())
        }

        fn lock_state(&self, _path: &Path) -> PlatformResult<Box<dyn StateLock>> {
            Ok(Box::new(HostLock))
        }
    }

    impl ToolRunner for LoopHost {
        fn run(
            &self,
            program: Program,
            _args: &[String],
            _deadline: std::time::Duration,
        ) -> Launched<ToolRun> {
            self.tool_calls.lock().unwrap().push(program);
            match self.tool_replies.lock().unwrap().pop_front() {
                Some(run) => Launched::Started(run),
                None => Launched::Started(ToolRun {
                    outcome: ToolOutcome::Indeterminate(
                        diskedit::platform::IndeterminateReason::WaitFailed(
                            "scripted tool replies exhausted".to_owned(),
                        ),
                    ),
                    stdout: String::new(),
                    stderr: "scripted tool replies exhausted".to_owned(),
                }),
            }
        }

        fn check_arguments(&self, _program: Program) -> &'static [&'static str] {
            &[]
        }

        fn tool_available(&self, _program: Program) -> bool {
            true
        }

        fn tool_name(&self, program: Program) -> &'static str {
            if program.kind() == ProgramKind::Losetup {
                "losetup"
            } else {
                "probe"
            }
        }

        fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
            Ok(vec![0x5A; len])
        }
    }

    impl TargetIo for LoopHost {
        fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
            Ok(self.handle())
        }

        fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
            Ok(self.handle())
        }

        fn open_target_direct(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
            Ok(self.handle())
        }

        fn path_kind(&self, _path: &Path) -> TargetKind {
            TargetKind::File
        }

        fn supports_writes(&self) -> bool {
            true
        }

        fn partition_node_probe(&self, _path: &Path) -> PlatformResult<bool> {
            Ok(false)
        }

        fn identity(&self, _path: &Path) -> PlatformResult<Fingerprint> {
            Ok(IDENTITY)
        }

        fn compare_devices(&self, _target: &Path, _reported: &Path) -> DeviceMatch {
            DeviceMatch::Same
        }
    }

    impl diskedit::platform::OccupancyProbe for LoopHost {
        fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
            Ok(Occupancy::Idle)
        }

        fn occupancy_attached_to(
            &self,
            _path: &Path,
            _handle: &dyn TargetHandle,
            _request: OccupancyRequest,
        ) -> PlatformResult<Occupancy> {
            Ok(Occupancy::Idle)
        }

        fn minimum_content_bytes(&self, _path: &Path) -> PlatformResult<Option<u64>> {
            Ok(None)
        }

        fn content_occupancy_at(&self, _path: &Path, _offset: u64) -> PlatformResult<Occupancy> {
            Ok(Occupancy::Idle)
        }

        fn partition_occupancy(&self, _disk: &Path, _number: u32) -> PlatformResult<Occupancy> {
            Ok(Occupancy::Idle)
        }
    }

    impl MountControl for LoopHost {
        fn filesystem_ready(&self, _path: &Path) -> bool {
            true
        }

        fn mount_facts(&self, _path: &Path) -> PlatformResult<MountFacts> {
            Err(PlatformError::not_supported("mount facts not modeled"))
        }

        fn device_mount_point(&self, _device: &Path) -> PlatformResult<Option<PathBuf>> {
            Ok(None)
        }

        fn verify_online_mount_device(
            &self,
            _facts: &diskedit::platform::MountedFacts,
            _disk_rdev: Option<u64>,
        ) -> PlatformResult<()> {
            Err(PlatformError::not_supported("online mount not modeled"))
        }

        fn partition_mount(&self, _disk: &Path, _partition: u32) -> PlatformResult<PartitionMount> {
            Err(PlatformError::not_supported("partition mount not modeled"))
        }

        fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
            Err(PlatformError::not_supported("swap not modeled"))
        }

        fn resize_partition_live(
            &self,
            _disk: &Path,
            _partition: u32,
            _start_bytes: u64,
            _len_bytes: u64,
            _expected: Fingerprint,
        ) -> PlatformResult<()> {
            Err(PlatformError::not_supported("live resize not modeled"))
        }

        fn kernel_partition(
            &self,
            _disk: &Path,
            _partition: u32,
        ) -> PlatformResult<Option<(u64, u64)>> {
            Err(PlatformError::not_supported("kernel geometry not modeled"))
        }

        fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
            Err(PlatformError::not_supported(
                "kernel partitions not modeled",
            ))
        }

        fn bind_loop(&self, _path: &Path, _offset: u64, _len: u64) -> Launched<LoopBindOutcome> {
            self.loop_replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    Launched::Unstarted(PlatformError::not_supported("no scripted loop binding"))
                })
        }

        fn release_loop(&self, _binding: LoopBinding) -> PlatformResult<()> {
            self.loop_release_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_loop_release {
                Err(PlatformError::not_applicable(
                    "injected loop detach failure",
                ))
            } else {
                Ok(())
            }
        }

        fn verify_loop_binding(
            &self,
            _binding: &LoopBinding,
            _target: &Path,
            _expected_target: Fingerprint,
            _offset: u64,
            _len: u64,
        ) -> PlatformResult<()> {
            if self.verify_loop_error {
                Err(PlatformError::parse("injected loop verify failure"))
            } else {
                Ok(())
            }
        }

        fn open_verified_partition(
            &self,
            _disk: &Path,
            _expected_disk_rdev: Option<u64>,
            _partition: u32,
            _start: u64,
            _len: u64,
        ) -> PlatformResult<PathBuf> {
            Err(PlatformError::not_supported("partition node not modeled"))
        }

        fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
            Err(PlatformError::not_supported("partition node not modeled"))
        }
    }

    impl diskedit::platform::HostEnvironment for LoopHost {
        fn carrier(&self) -> PlatformResult<Option<Box<dyn diskedit::platform::Carrier>>> {
            Ok(None)
        }

        fn create_directory_all(&self, _path: &Path) -> PlatformResult<()> {
            Ok(())
        }

        fn remove_directory(&self, _path: &Path) -> PlatformResult<()> {
            Ok(())
        }

        fn remove_directory_tree(&self, _path: &Path) -> PlatformResult<()> {
            Ok(())
        }

        fn temporary_directory(&self, _tag: &str) -> PlatformResult<PathBuf> {
            Ok(PathBuf::from("/state/host-mount"))
        }
    }

    fn image_check_query() -> CheckQuery {
        CheckQuery {
            program: Program::from_kind(ProgramKind::E2fsck),
            partition: 1,
            content: ContentKind::Filesystem(FsKind::Ext),
            target: CheckTarget::ImageRegion {
                path: PathBuf::from("disk.img"),
                identity: Some(IDENTITY),
                offset: 4096,
                len: 8192,
            },
        }
    }

    fn content_plan(
        step: StepKind,
        region: Region,
        target: &[u8],
    ) -> diskedit::app::decide::ConfirmedPlan {
        let stamp_region = Region::sized(0, 512).expect("stamp region");
        let stamp = TableSnapshot::from_parts(vec![stamp_region], &[&target[..512]]);
        let context = WriteContext::new(
            stamp,
            OccupancySnapshot {
                scope: OccupancyScope::Target,
                occupancy: Occupancy::Idle,
                partition: None,
                extra_partitions: Vec::new(),
            },
            GeometryExpectation::NotApplicable(512),
        );
        let plan = Plan::write(
            vec![Step::new(step, vec![region])],
            IDENTITY.try_strong().expect("strong identity"),
            context,
        )
        .expect("content plan");
        confirm(
            plan,
            true,
            &diskedit_core::evidence::Observation::known(
                IDENTITY,
                diskedit_core::evidence::Source::new("test"),
            ),
        )
        .expect("confirmed content plan")
    }

    fn assert_check_unavailable_report(result: &DiagnoseResult, message_needle: &str) {
        assert!(
            matches!(result, DiagnoseResult::CheckUnavailable { .. }),
            "expected CheckUnavailable, got {result:?}"
        );
        assert_eq!(result.status(), "check_unavailable");
        assert!(!result.completed());
        assert_eq!(result.conclusion(), None);
        assert_eq!(exit::exit_of_diagnose(result), 3);
        assert_eq!(exit::exit_of_diagnose(result), exit::REFUSED);
        let value: serde_json::Value = serde_json::from_str(&json::check(result)).expect("json");
        assert_eq!(value["status"], "check_unavailable");
        assert_eq!(value["certified"], false);
        assert_eq!(value["completed"], false);
        assert!(value["conclusion"].is_null());
        let message = result.message();
        assert!(
            message.is_ascii(),
            "detach failure message must be ASCII: {message}"
        );
        assert!(message.contains(message_needle), "{message}");
        assert!(
            !message.contains("changed no persistent state"),
            "{message}"
        );
    }

    #[test]
    fn unsupported_platforms_release_loop_returns_not_supported() {
        use diskedit::platform::{MountControl, PlatformError, UnsupportedPlatform};

        let unbound = || LoopBinding::new(PathBuf::from(LOOP_NODE));
        assert!(matches!(
            UnsupportedPlatform.release_loop(unbound()),
            Err(PlatformError::NotSupported(_))
        ));
        #[cfg(not(target_os = "linux"))]
        assert!(matches!(
            diskedit::platform::host().release_loop(unbound()),
            Err(PlatformError::NotSupported(_))
        ));
    }

    #[test]
    fn check_release_success_preserves_clean_and_refused_with_one_release() {
        let clean_host = LoopHost::with_bytes(vec![0x11; 16384]).with_scripted_loop();
        clean_host.push_tool(ToolOutcome::Succeeded, "No errors detected\n");
        let clean = diagnose::run(&clean_host, &image_check_query());
        assert!(matches!(clean, DiagnoseResult::Clean { .. }), "{clean:?}");
        assert_eq!(clean.status(), "clean");
        assert!(clean.completed());
        assert_eq!(exit::exit_of_diagnose(&clean), 0);
        assert_eq!(clean_host.release_calls(), 1);

        let refused_host = LoopHost::with_bytes(vec![0x11; 16384]).with_scripted_loop();
        refused_host.push_tool(ToolOutcome::Failed(16), "invalid parameter");
        let refused = diagnose::run(&refused_host, &image_check_query());
        assert!(
            matches!(refused, DiagnoseResult::Refused { .. }),
            "{refused:?}"
        );
        assert_eq!(refused.status(), "refused");
        assert_eq!(exit::exit_of_diagnose(&refused), 3);
        assert_eq!(refused_host.release_calls(), 1);
    }

    #[test]
    fn check_release_failure_overrides_clean_refused_and_loop_verify_failure() {
        for case in ["clean", "refused", "verify"] {
            let mut host = LoopHost::with_bytes(vec![0x11; 16384]).with_scripted_loop();
            host.fail_loop_release = true;
            if case == "verify" {
                host.verify_loop_error = true;
                host.push_tool(ToolOutcome::Succeeded, "No errors detected\n");
            } else if case == "refused" {
                host.push_tool(ToolOutcome::Failed(16), "invalid parameter");
            } else {
                host.push_tool(ToolOutcome::Succeeded, "No errors detected\n");
            }
            let result = diagnose::run(&host, &image_check_query());
            assert_check_unavailable_report(&result, "loop detach");
            assert!(
                result.message().contains(LOOP_NODE),
                "message must name the leftover loop node: {result:?}"
            );
            assert!(
                result.message().contains("detach it manually"),
                "message must give manual detach guidance: {result:?}"
            );
            assert!(
                result.message().contains(" -d "),
                "message must show manual detach command form: {result:?}"
            );
            assert_eq!(
                host.release_calls(),
                1,
                "each path must release the loop exactly once (case {case})"
            );
            if case == "verify" {
                assert!(
                    host.tool_calls.lock().unwrap().is_empty(),
                    "checker must not run when loop verification failed"
                );
            }
        }
    }

    #[test]
    fn check_refusal_output_uses_bounded_suffix_without_dangling_colon() {
        let host = LoopHost::with_bytes(vec![0x11; 16384]).with_scripted_loop();
        host.push_tool(
            ToolOutcome::Failed(16),
            &format!("{}tail-marker-invalid-parameter", "q".repeat(6000)),
        );
        let result = diagnose::run(&host, &image_check_query());
        assert!(
            matches!(result, DiagnoseResult::Refused { .. }),
            "{result:?}"
        );
        assert!(
            result.message().chars().count() < 1200,
            "refusal tail must be bounded, got {} chars",
            result.message().chars().count()
        );
        assert!(
            result.message().contains("tail-marker-invalid-parameter"),
            "tail end must be preserved: {result:?}"
        );

        let empty_host = LoopHost::with_bytes(vec![0x11; 16384]).with_scripted_loop();
        empty_host.push_tool(ToolOutcome::Failed(16), "");
        let empty_result = diagnose::run(&empty_host, &image_check_query());
        assert!(
            empty_result
                .message()
                .ends_with("before examining the filesystem"),
            "empty output must not leave a dangling colon: {empty_result:?}"
        );
        assert_eq!(host.release_calls(), 1);
        assert_eq!(empty_host.release_calls(), 1);
    }

    #[test]
    fn filesystem_write_release_failure_keeps_record_and_reports_exit_five() {
        let bytes = vec![0x11u8; 16384];
        let host = {
            let mut host = LoopHost::with_bytes(bytes.clone()).with_scripted_loop();
            host.fail_loop_release = true;
            host
        };
        host.push_tool(ToolOutcome::Succeeded, "");
        host.push_tool(ToolOutcome::Succeeded, "ext4\n");
        let plan = content_plan(
            StepKind::MakeFilesystem {
                partition: 1,
                filesystem: MkfsKind::Ext4,
                label: None,
            },
            Region::sized(4096, 8192).expect("region"),
            &bytes,
        );
        let outcome = diskedit::app::execute::run(&host, Path::new("disk.img"), &plan);
        assert_ne!(
            outcome.state(),
            ExecutionState::Committed,
            "unconfirmed loop release must not report Committed: {outcome:?}"
        );
        assert_eq!(
            outcome.state(),
            ExecutionState::NeedsRecovery,
            "{outcome:?}"
        );
        assert_eq!(
            outcome.failure(),
            Some(diskedit::app::execute::FailureKind::NeedsRecovery)
        );
        assert_eq!(exit::exit_of(&outcome), 5);
        assert_eq!(exit::exit_of(&outcome), exit::PARTIAL);
        assert!(host.record_count() > 0, "recovery record must be retained");
        assert_eq!(host.release_calls(), 1);
        let reason = outcome.reason().expect("reason");
        assert!(reason.contains(LOOP_NODE), "{reason}");
        assert!(reason.contains(" -d "), "{reason}");
    }

    #[test]
    fn filesystem_write_release_success_commits_and_releases_once() {
        let bytes = vec![0x11u8; 16384];
        let host = LoopHost::with_bytes(bytes.clone()).with_scripted_loop();
        host.push_tool(ToolOutcome::Succeeded, "");
        host.push_tool(ToolOutcome::Succeeded, "ext4\n");
        let plan = content_plan(
            StepKind::MakeFilesystem {
                partition: 1,
                filesystem: MkfsKind::Ext4,
                label: None,
            },
            Region::sized(4096, 8192).expect("region"),
            &bytes,
        );
        let outcome = diskedit::app::execute::run(&host, Path::new("disk.img"), &plan);
        assert_eq!(outcome.state(), ExecutionState::Committed, "{outcome:?}");
        assert!(outcome.succeeded());
        assert_eq!(exit::exit_of(&outcome), 0);
        assert_eq!(host.record_count(), 0, "clean commit removes the record");
        assert_eq!(host.release_calls(), 1);
    }

    fn lvm_shrink_fixture(fail_release: bool) -> (LoopHost, diskedit::app::decide::ConfirmedPlan) {
        let total = 12 * 1024 * 1024usize;
        let bytes = vec![0x22u8; total];
        let mut host = LoopHost::with_bytes(bytes.clone()).with_scripted_loop();
        host.fail_loop_release = fail_release;
        let region_len = 8 * 1024 * 1024u64;
        let row = format!("/dev/fake-pv|{region_len}|{region_len}|1048576|8|0\n");
        host.push_tool(ToolOutcome::Succeeded, &row);
        host.push_tool(ToolOutcome::Succeeded, "");
        host.push_tool(ToolOutcome::Succeeded, &row);
        let region = Region::sized(4 * 1024 * 1024, region_len).expect("pv region");
        let plan = content_plan(
            StepKind::LvmPvShrink {
                partition: 1,
                start_bytes: region.start(),
                bytes: region_len,
            },
            region,
            &bytes,
        );
        (host, plan)
    }

    #[test]
    fn lvm_write_release_failure_keeps_record_and_reports_exit_five() {
        let (host, plan) = lvm_shrink_fixture(true);
        let outcome = diskedit::app::execute::run(&host, Path::new("disk.img"), &plan);
        assert_ne!(outcome.state(), ExecutionState::Committed, "{outcome:?}");
        assert_eq!(
            outcome.state(),
            ExecutionState::NeedsRecovery,
            "{outcome:?}"
        );
        assert_eq!(exit::exit_of(&outcome), 5);
        assert!(
            host.record_count() > 0,
            "LVM recovery record must be retained"
        );
        assert_eq!(host.release_calls(), 1);
        let reason = outcome.reason().expect("reason");
        assert!(reason.contains(LOOP_NODE), "{reason}");
        assert!(reason.contains(" -d "), "{reason}");
    }

    #[test]
    fn lvm_write_release_success_commits_and_releases_once() {
        let (host, plan) = lvm_shrink_fixture(false);
        let outcome = diskedit::app::execute::run(&host, Path::new("disk.img"), &plan);
        assert_eq!(outcome.state(), ExecutionState::Committed, "{outcome:?}");
        assert_eq!(exit::exit_of(&outcome), 0);
        assert_eq!(host.record_count(), 0);
        assert_eq!(host.release_calls(), 1);
    }
}
