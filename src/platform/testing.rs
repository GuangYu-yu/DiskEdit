//! 单元测试共用的六角色宿主替身。
//!
//! 记录、目标、外部工具与占用都由同一组字段回答；各测试模块只按需配置或读取
//! 这些字段，共用同一套端口实现。替身不触碰真实文件系统与内核，只模拟宿主
//! 事实，未配置的能力显式失败，不假装成功。

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use diskedit_core::fingerprint::Fingerprint;
use diskedit_core::fs::Program;

use crate::platform::{
    DeviceMatch, IndeterminateReason, Launched, LoopBindOutcome, LoopBinding, Occupancy, Platform,
    PlatformError, PlatformResult, RecordEntry, StateLock, TargetHandle, TargetIo, TargetKind,
    ToolRun,
};

/// 测试目标默认身份；各模块用同一常量比较计划绑定。
pub(crate) const IDENTITY: Fingerprint = Fingerprint::strong([0x42; 32]);
/// 内存目标的扇区大小。
pub(crate) const SECTOR: usize = 512;

/// 外部工具调用后可对测试目标施加的副作用。
pub type ToolEffect = Box<dyn Fn(Program, &[String]) + Send>;
/// 按程序与参数返回预设工具结局的钩子；返回 `None` 时回退到 `replies` 队列。
pub type ToolHook = Arc<dyn Fn(Program, &[String]) -> Option<ToolRun> + Send + Sync>;

type CarrierReplies =
    Arc<Mutex<VecDeque<Launched<crate::platform::PlatformResult<crate::platform::OnlineReport>>>>>;
type OccupancyHook =
    Arc<dyn Fn(&Path, crate::platform::OccupancyRequest) -> Option<Occupancy> + Send + Sync>;

/// 六角色宿主替身。
pub(crate) struct FakePlatform {
    /// 记录根；`Some("/state")` 是记录相关测试的默认值。
    pub state_root: Option<PathBuf>,
    /// 记录位置到字节的映射。
    pub files: Mutex<BTreeMap<PathBuf, Vec<u8>>>,
    /// 置位后下一次完整记录写入失败，随后自动复位。
    pub fail_next_write: AtomicBool,
    /// 置位后下一次记录删除失败，随后自动复位。
    pub fail_next_remove: AtomicBool,
    /// 置位后下一次记录写入先落盘再报目录项状态不确定，随后自动复位。
    pub fail_next_write_uncertain: AtomicBool,
    /// 置位后下一次记录删除先生效再报目录项状态不确定，随后自动复位。
    pub fail_next_remove_uncertain: AtomicBool,
    /// 置位后下一次打开读写目标失败，随后自动复位；只读打开不消耗该位。
    pub fail_next_open_target: AtomicBool,
    /// 置位后下一次只读打开目标失败，随后自动复位。
    pub fail_next_open_read_only: AtomicBool,
    /// 记录位置累计写入的字节数。
    pub state_bytes: AtomicUsize,
    /// 外部工具按顺序回答的结果。
    pub replies: Mutex<VecDeque<ToolRun>>,
    /// 显式注入的 spawn 前工具启动失败（不消耗 `replies`）。
    pub tool_spawn_errors: Mutex<VecDeque<PlatformError>>,
    /// `bind_loop` 按顺序回答的结局；耗尽时返回 `Unstarted(NotSupported)`。
    pub loop_replies: Mutex<VecDeque<Launched<LoopBindOutcome>>>,
    /// `verify_loop_binding` 是否放行已绑定的 loop。
    pub loop_verify_ok: bool,
    /// `release_loop` 的调用次数。
    pub loop_release_calls: AtomicUsize,
    /// 置位后 `release_loop` 返回解绑失败错误。
    pub fail_loop_release: bool,
    /// 外部工具调用记录。
    pub calls: Mutex<Vec<(Program, Vec<String>)>>,
    /// 模拟外部工具对目标的写入副作用；参数为程序身份与调用参数。
    pub tool_effect: Mutex<Option<ToolEffect>>,
    /// 按程序与参数给出预设工具结局的钩子；返回 `None` 时回到 `replies` 队列。
    pub run_hook: Option<ToolHook>,
    /// 外部工具是否可用。
    pub tools_available: bool,
    /// 整目标占用结论；`None` 表示未配置探测结果，端口返回 `not_supported` 错误而不是报空闲。
    pub occupancy: Mutex<Option<Occupancy>>,
    /// 绑定到已打开句柄的占用结论；`None` 表示与路径探测共用结论。
    pub attached_occupancy: Mutex<Option<Occupancy>>,
    /// 镜像分区内容占用；`None` 表示该用例没有配置探测结果，端口显式拒绝。
    pub content_occupancy: Mutex<Option<Occupancy>>,
    /// 节点缺失时按内核拓扑探测的分区占用；`None` 表示未配置，端口显式拒绝。
    pub partition_occupancy: Mutex<Option<Occupancy>>,
    /// 平台路径身份；`None` 表示仍是默认身份。
    pub identity: Option<Fingerprint>,
    /// 身份探测返回非“不支持”的读取错误。
    pub identity_error: bool,
    /// 身份探测明确返回 `NotSupported`。
    pub identity_not_supported: bool,
    /// 已打开目标句柄自证的身份；默认给出测试身份，`None` 表示不支持。
    pub handle_identity: Option<Fingerprint>,
    /// 目标字节；`None` 表示本替身不提供目标。
    pub target: Option<Arc<Mutex<Vec<u8>>>>,
    /// 第 N 次目标写入失败；0 表示不注入失败。
    pub fail_write_at: Arc<AtomicUsize>,
    /// 第 N 次目标读取失败；0 表示不注入失败。
    pub fail_read_at: Arc<AtomicUsize>,
    /// 目标屏障失败；0 表示不注入失败。
    pub fail_barrier_at: Arc<AtomicUsize>,
    /// 已发生的目标屏障次数。
    pub(crate) barrier_calls: Arc<AtomicUsize>,
    /// 记录写、删与目标屏障的发生顺序。
    pub events: Arc<Mutex<Vec<&'static str>>>,
    /// 已经取得的锁文件路径，按取得顺序记录。
    pub lock_paths: Mutex<Vec<PathBuf>>,
    /// 载体临时目录。
    pub temp: Option<PathBuf>,
    /// 被清理的目录记录。
    pub removed: Mutex<Vec<PathBuf>>,
    /// 目标形态。
    pub path_kind: TargetKind,
    /// 已打开块设备句柄回报的 rdev；`None` 模拟无法证明。
    pub block_rdev: Option<u64>,
    /// `partition_node_probe_handle` 的模拟结论；默认整盘。
    pub handle_is_partition: bool,
    /// 允许通过严格核验的分区号、起点与长度；同时记录所有调用。
    pub verified_partition: Mutex<Option<(u32, u64, u64)>>,
    pub partition_verification_calls: Mutex<Vec<(u32, u64, u64)>>,
    /// `compare_devices` 的答复；默认证明不了相同。
    pub device_match: DeviceMatch,
    /// 设备反查到的唯一挂载点；`None` 表示未挂载。
    pub device_mount_point: Option<PathBuf>,
    /// 挂载点反查回报的挂载事实；`None` 表示本宿主不解析挂载点。
    pub mount_facts_reply: Option<crate::platform::MountFacts>,
    /// 内核分区几何；`None` 时 `kernel_partition` 显式报不支持。
    pub kernel_geometry: Option<(u64, u64)>,
    /// 内核子分区号枚举结果；`None` 保持未配置时的显式 `not_supported` 错误。
    pub kernel_partitions_reply: Option<Vec<u32>>,
    /// 分区挂载状态回答；`None` 保持显式 `not_supported` 错误。
    pub partition_mount_reply: Option<crate::platform::PartitionMount>,
    /// 分区活动 swap 回答；`None` 保持显式 `not_supported` 错误。
    pub swap_active_reply: Option<bool>,
    /// 分区设备节点定位结果；`None` 保持显式 `not_supported` 错误。
    pub partition_device_reply: Option<PathBuf>,
    /// 载体回答队列；`Some` 表示配置载体，`None` 表示无载体。
    pub carrier_replies: Option<CarrierReplies>,
    /// 读写打开时替换句柄的字节缓冲与身份；只影响 `open_target`，不影响只读探针句柄。
    pub rw_open_override: Option<(Arc<Mutex<Vec<u8>>>, Fingerprint)>,
    /// 记录写入成功后的测试回调；测试借此在意图落盘后注入占用或 loop 变化。
    pub after_write_record: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// 绑定句柄占用探测的覆盖回调；返回 `Some` 时直接作为本次探测结论。
    pub attached_occupancy_hook: Option<OccupancyHook>,
    /// `filesystem_ready` 的显式回答；`None` 保持默认 `false`。
    pub filesystem_ready_reply: Option<bool>,
    /// loop 绑定复核是否放行；`Some` 回调优先于 `loop_verify_ok`。
    pub loop_verify_hook: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl Default for FakePlatform {
    fn default() -> Self {
        Self {
            state_root: Some(PathBuf::from("/state")),
            files: Mutex::new(BTreeMap::new()),
            fail_next_write: AtomicBool::new(false),
            fail_next_remove: AtomicBool::new(false),
            fail_next_write_uncertain: AtomicBool::new(false),
            fail_next_remove_uncertain: AtomicBool::new(false),
            fail_next_open_target: AtomicBool::new(false),
            fail_next_open_read_only: AtomicBool::new(false),
            state_bytes: AtomicUsize::new(0),
            replies: Mutex::new(VecDeque::new()),
            tool_spawn_errors: Mutex::new(VecDeque::new()),
            loop_replies: Mutex::new(VecDeque::new()),
            loop_verify_ok: false,
            loop_release_calls: AtomicUsize::new(0),
            fail_loop_release: false,
            calls: Mutex::new(Vec::new()),
            tool_effect: Mutex::new(None),
            run_hook: None,
            tools_available: true,
            occupancy: Mutex::new(None),
            attached_occupancy: Mutex::new(None),
            content_occupancy: Mutex::new(None),
            partition_occupancy: Mutex::new(None),
            identity: None,
            identity_error: false,
            identity_not_supported: false,
            handle_identity: Some(IDENTITY),
            target: None,
            fail_write_at: Arc::new(AtomicUsize::new(0)),
            fail_read_at: Arc::new(AtomicUsize::new(0)),
            fail_barrier_at: Arc::new(AtomicUsize::new(0)),
            barrier_calls: Arc::new(AtomicUsize::new(0)),
            events: Arc::new(Mutex::new(Vec::new())),
            lock_paths: Mutex::new(Vec::new()),
            temp: None,
            removed: Mutex::new(Vec::new()),
            path_kind: TargetKind::Other,
            block_rdev: None,
            handle_is_partition: false,
            verified_partition: Mutex::new(None),
            partition_verification_calls: Mutex::new(Vec::new()),
            device_match: DeviceMatch::Unknown(
                "this host cannot compare device identities".to_owned(),
            ),
            device_mount_point: None,
            mount_facts_reply: None,
            kernel_geometry: None,
            kernel_partitions_reply: None,
            partition_mount_reply: None,
            swap_active_reply: None,
            partition_device_reply: None,
            carrier_replies: None,
            rw_open_override: None,
            after_write_record: Mutex::new(None),
            attached_occupancy_hook: None,
            filesystem_ready_reply: None,
            loop_verify_hook: None,
        }
    }
}

impl FakePlatform {
    /// 带一个内存目标的替身。
    pub(crate) fn with_target(bytes: Vec<u8>) -> Self {
        Self {
            target: Some(Arc::new(Mutex::new(bytes))),
            path_kind: TargetKind::File,
            ..Self::default()
        }
    }

    /// 只回答一次工具调用的替身。
    pub(crate) fn with(stdout: &str) -> Self {
        Self::with_replies(vec![ToolRun {
            outcome: crate::platform::ToolOutcome::Succeeded,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }])
    }

    /// 按顺序回答工具调用的替身。
    pub(crate) fn with_replies(replies: Vec<ToolRun>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            ..Self::default()
        }
    }

    /// 记录临时目录并配置工具回答的替身。
    pub(crate) fn with_temp_dir(temp: PathBuf, replies: Vec<ToolRun>) -> Self {
        Self {
            temp: Some(temp),
            ..Self::with_replies(replies)
        }
    }

    /// 显式配置内核子分区号枚举结果。
    pub(crate) fn with_kernel_partitions(mut self, numbers: Vec<u32>) -> Self {
        self.kernel_partitions_reply = Some(numbers);
        self
    }

    /// 显式配置目标占用结论；未配置时占用端口返回 `NotSupported`，不默认空闲。
    pub(crate) fn with_occupancy(self, occupancy: Occupancy) -> Self {
        *self.occupancy.lock().unwrap() = Some(occupancy);
        self
    }

    /// 显式配置镜像分区内容探测的已知结论；未调用时端口返回 `NotSupported`。
    pub(crate) fn with_content_occupancy(self, occupancy: Occupancy) -> Self {
        *self.content_occupancy.lock().unwrap() = Some(occupancy);
        self
    }

    /// 显式配置节点缺失时的分区占用结论；未配置时端口返回 `NotSupported`。
    pub(crate) fn with_partition_occupancy(self, occupancy: Occupancy) -> Self {
        *self.partition_occupancy.lock().unwrap() = Some(occupancy);
        self
    }

    /// 目标当前字节。
    pub(crate) fn target_bytes(&self) -> Vec<u8> {
        self.target
            .as_ref()
            .expect("替身未配置目标")
            .lock()
            .unwrap()
            .clone()
    }

    /// 外部工具调用记录。
    pub(crate) fn calls(&self) -> Vec<(Program, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }

    /// 被清理的目录。
    pub(crate) fn removed(&self) -> Vec<PathBuf> {
        self.removed.lock().unwrap().clone()
    }

    /// 已尝试的目标屏障次数。
    pub(crate) fn barrier_calls(&self) -> usize {
        self.barrier_calls.load(Ordering::SeqCst)
    }
}

struct Lock;

impl StateLock for Lock {}

impl crate::platform::RecordStore for FakePlatform {
    fn state_root(&self) -> Option<PathBuf> {
        self.state_root.clone()
    }

    fn is_directory(&self, _path: &Path) -> bool {
        true
    }

    fn list_record_entries(
        &self,
        _root: &Path,
        _name: &str,
    ) -> PlatformResult<crate::platform::RecordListing> {
        Ok(Vec::new().into())
    }

    fn read_record(&self, path: &Path) -> PlatformResult<RecordEntry> {
        Ok(match self.files.lock().unwrap().get(path).cloned() {
            Some(bytes) => RecordEntry::Contents(bytes),
            None => RecordEntry::Absent,
        })
    }

    fn write_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        let event = match diskedit_core::record::decode(bytes) {
            Ok(decoded) => match decoded.frames.last().map(|frame| frame.kind) {
                Some(diskedit_core::record::FrameKind::Progress) => "completion-record",
                Some(diskedit_core::record::FrameKind::Committed) => "commit-record",
                _ => "record-write",
            },
            Err(_) => "record-write",
        };
        self.events.lock().unwrap().push(event);
        if self.fail_next_write.swap(false, Ordering::SeqCst) {
            return Err(PlatformError::parse("injected record write failure"));
        }
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        self.state_bytes.fetch_add(bytes.len(), Ordering::SeqCst);
        if self.fail_next_write_uncertain.swap(false, Ordering::SeqCst) {
            return Err(PlatformError::record_state_uncertain(
                path,
                "injected record directory sync failure",
            ));
        }
        let hook = self.after_write_record.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
        Ok(())
    }

    fn create_record(&self, path: &Path, bytes: &[u8]) -> PlatformResult<()> {
        {
            let files = self.files.lock().unwrap();
            if files.contains_key(path) {
                return Err(PlatformError::io(
                    path,
                    std::io::Error::new(std::io::ErrorKind::AlreadyExists, "record exists"),
                ));
            }
        }
        self.write_record(path, bytes)
    }

    fn remove_record(&self, path: &Path) -> PlatformResult<()> {
        self.events.lock().unwrap().push("record-remove");
        if self.fail_next_remove.swap(false, Ordering::SeqCst) {
            return Err(PlatformError::parse("injected record removal failure"));
        }
        self.files.lock().unwrap().remove(path);
        if self
            .fail_next_remove_uncertain
            .swap(false, Ordering::SeqCst)
        {
            return Err(PlatformError::record_state_uncertain(
                path,
                "injected record directory sync failure",
            ));
        }
        Ok(())
    }

    fn rename_record(&self, from: &Path, to: &Path) -> PlatformResult<()> {
        let mut files = self.files.lock().unwrap();
        if let Some(bytes) = files.remove(from) {
            files.insert(to.to_path_buf(), bytes);
        }
        Ok(())
    }

    fn lock_state(&self, path: &Path) -> PlatformResult<Box<dyn StateLock>> {
        self.lock_paths.lock().unwrap().push(path.to_path_buf());
        Ok(Box::new(Lock))
    }
}

impl crate::platform::ToolRunner for FakePlatform {
    fn check_arguments(&self, _program: Program) -> &'static [&'static str] {
        &[]
    }

    fn run(
        &self,
        program: Program,
        args: &[String],
        _deadline: std::time::Duration,
    ) -> Launched<ToolRun> {
        self.calls.lock().unwrap().push((program, args.to_vec()));
        if let Some(error) = self.tool_spawn_errors.lock().unwrap().pop_front() {
            return Launched::Unstarted(error);
        }
        if let Some(hook) = &self.run_hook
            && let Some(reply) = hook(program, args)
        {
            return Launched::Started(reply);
        }
        let reply = self.replies.lock().unwrap().pop_front();
        let Some(reply) = reply else {
            // 脚本耗尽说明测试未按真实调用序列准备回答，不能冒充"工具未启动"而撤回记录；
            // 按已启动但结局不明保守失败，强制待恢复归档。
            let why = "the test platform exhausted its scripted tool replies".to_owned();
            return Launched::Started(ToolRun {
                outcome: crate::platform::ToolOutcome::Indeterminate(
                    IndeterminateReason::WaitFailed(why.clone()),
                ),
                stdout: String::new(),
                stderr: why,
            });
        };
        let effect = self.tool_effect.lock().unwrap().take();
        if let Some(effect) = effect {
            effect(program, args);
        }
        Launched::Started(reply)
    }

    fn tool_available(&self, _program: Program) -> bool {
        self.tools_available
    }

    fn tool_name(&self, _program: Program) -> &'static str {
        if self.tools_available {
            "probe"
        } else {
            "unavailable"
        }
    }

    fn entropy(&self, len: usize) -> PlatformResult<Vec<u8>> {
        Ok(vec![0u8; len])
    }
}

impl FakePlatform {
    fn make_handle(
        &self,
        bytes: Arc<Mutex<Vec<u8>>>,
        identity: Option<Fingerprint>,
    ) -> Box<dyn TargetHandle> {
        Box::new(FakeTarget {
            bytes,
            identity,
            fail_write_at: Arc::clone(&self.fail_write_at),
            fail_read_at: Arc::clone(&self.fail_read_at),
            fail_barrier_at: Arc::clone(&self.fail_barrier_at),
            events: Arc::clone(&self.events),
            barriers: Arc::clone(&self.barrier_calls),
            writes: Arc::new(AtomicUsize::new(0)),
            reads: Arc::new(AtomicUsize::new(0)),
            block_rdev: self.block_rdev,
        })
    }

    fn open_handle(&self) -> PlatformResult<Box<dyn TargetHandle>> {
        let Some(bytes) = &self.target else {
            return Err(PlatformError::not_supported("no target in this test"));
        };
        Ok(self.make_handle(Arc::clone(bytes), self.handle_identity))
    }
}

impl TargetIo for FakePlatform {
    fn open_target(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        if self.fail_next_open_target.swap(false, Ordering::SeqCst) {
            return Err(PlatformError::parse("injected target open failure"));
        }
        if let Some((bytes, identity)) = &self.rw_open_override {
            return Ok(self.make_handle(Arc::clone(bytes), Some(*identity)));
        }
        self.open_handle()
    }

    fn open_target_read_only(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        if self.fail_next_open_read_only.swap(false, Ordering::SeqCst) {
            return Err(PlatformError::parse(
                "injected read-only target open failure",
            ));
        }
        self.open_handle()
    }

    fn open_target_direct(&self, _path: &Path) -> PlatformResult<Box<dyn TargetHandle>> {
        self.open_handle()
    }

    fn path_kind(&self, _path: &Path) -> TargetKind {
        self.path_kind
    }

    fn partition_node_probe(&self, _path: &Path) -> PlatformResult<bool> {
        Ok(self.handle_is_partition)
    }

    fn partition_node_probe_handle(&self, _handle: &dyn TargetHandle) -> PlatformResult<bool> {
        Ok(self.handle_is_partition)
    }

    fn identity(&self, _path: &Path) -> PlatformResult<Fingerprint> {
        if self.identity_error {
            return Err(PlatformError::parse("injected identity probe failure"));
        }
        if self.identity_not_supported {
            return Err(PlatformError::not_supported(
                "this host cannot probe target identity",
            ));
        }
        Ok(self.identity.unwrap_or(IDENTITY))
    }

    fn compare_devices(&self, _target: &Path, _reported: &Path) -> DeviceMatch {
        self.device_match.clone()
    }
}

impl crate::platform::OccupancyProbe for FakePlatform {
    fn occupancy(&self, _path: &Path) -> PlatformResult<Occupancy> {
        self.occupancy.lock().unwrap().clone().ok_or_else(|| {
            PlatformError::not_supported("this test has not configured a target occupancy probe")
        })
    }

    fn occupancy_for_lvm(&self, path: &Path) -> PlatformResult<Occupancy> {
        self.occupancy(path)
    }

    fn occupancy_attached_to(
        &self,
        path: &Path,
        _handle: &dyn TargetHandle,
        request: crate::platform::OccupancyRequest,
    ) -> PlatformResult<Occupancy> {
        if let Some(hook) = &self.attached_occupancy_hook
            && let Some(occupancy) = hook(path, request)
        {
            return Ok(occupancy);
        }
        if let Some(occupancy) = self.attached_occupancy.lock().unwrap().clone() {
            return Ok(occupancy);
        }
        match request {
            crate::platform::OccupancyRequest::Target => self.occupancy(path),
            crate::platform::OccupancyRequest::Lvm => self.occupancy_for_lvm(path),
            crate::platform::OccupancyRequest::Content { offset } => {
                self.content_occupancy_at(path, offset)
            }
        }
    }

    fn partition_occupancy(&self, _disk: &Path, _number: u32) -> PlatformResult<Occupancy> {
        self.partition_occupancy
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| {
                PlatformError::not_supported(
                    "this test has not configured a partition occupancy probe",
                )
            })
    }

    fn minimum_content_bytes(&self, _path: &Path) -> PlatformResult<Option<u64>> {
        Ok(None)
    }

    fn content_occupancy_at(&self, _path: &Path, _offset: u64) -> PlatformResult<Occupancy> {
        self.content_occupancy
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| {
                PlatformError::not_supported(
                    "this test has not configured image-partition content occupancy",
                )
            })
    }
}

impl crate::platform::MountControl for FakePlatform {
    fn filesystem_ready(&self, _path: &Path) -> bool {
        self.filesystem_ready_reply.unwrap_or(false)
    }

    fn mount_facts(&self, _path: &Path) -> PlatformResult<crate::platform::MountFacts> {
        match &self.mount_facts_reply {
            Some(facts) => Ok(facts.clone()),
            None => Err(PlatformError::not_supported(
                "this host does not resolve mount points",
            )),
        }
    }

    fn device_mount_point(&self, _device: &Path) -> PlatformResult<Option<PathBuf>> {
        Ok(self.device_mount_point.clone())
    }

    fn verify_online_mount_device(
        &self,
        _facts: &crate::platform::MountedFacts,
        _disk_rdev: Option<u64>,
    ) -> PlatformResult<()> {
        Err(PlatformError::not_supported(
            "the shared fake cannot verify an online mount device",
        ))
    }

    fn partition_mount(
        &self,
        _disk: &Path,
        _partition: u32,
    ) -> PlatformResult<crate::platform::PartitionMount> {
        match self.partition_mount_reply.clone() {
            Some(mount) => Ok(mount),
            None => Err(PlatformError::not_supported(
                "this host does not resolve partition mounts",
            )),
        }
    }

    fn swap_active(&self, _disk: &Path, _partition: u32) -> PlatformResult<bool> {
        match self.swap_active_reply {
            Some(active) => Ok(active),
            None => Err(PlatformError::not_supported(
                "this host does not report active swap",
            )),
        }
    }

    fn resize_partition_live(
        &self,
        _disk: &Path,
        _partition: u32,
        _start_bytes: u64,
        _len_bytes: u64,
        _expected: Fingerprint,
    ) -> PlatformResult<()> {
        Err(PlatformError::not_supported(
            "this host cannot resize a partition in the kernel view",
        ))
    }

    fn kernel_partition(
        &self,
        _disk: &Path,
        _partition: u32,
    ) -> PlatformResult<Option<(u64, u64)>> {
        match self.kernel_geometry {
            Some(geometry) => Ok(Some(geometry)),
            None => Err(PlatformError::not_supported(
                "the shared fake has no kernel partition-geometry backend",
            )),
        }
    }

    fn kernel_partitions(&self, _disk: &Path) -> PlatformResult<Vec<u32>> {
        match self.kernel_partitions_reply.clone() {
            Some(numbers) => Ok(numbers),
            None => Err(PlatformError::not_supported(
                "the shared fake cannot enumerate kernel partitions",
            )),
        }
    }

    fn bind_loop(&self, _path: &Path, _offset: u64, _len: u64) -> Launched<LoopBindOutcome> {
        match self.loop_replies.lock().unwrap().pop_front() {
            Some(reply) => reply,
            None => Launched::Unstarted(PlatformError::not_supported("no loop")),
        }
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
        let ok = match &self.loop_verify_hook {
            Some(hook) => hook(),
            None => self.loop_verify_ok,
        };
        if ok {
            Ok(())
        } else {
            Err(PlatformError::not_supported(
                "the shared fake cannot verify loop backing identity",
            ))
        }
    }

    fn open_verified_partition(
        &self,
        _disk: &Path,
        _expected_disk_rdev: Option<u64>,
        partition: u32,
        start: u64,
        len: u64,
    ) -> PlatformResult<PathBuf> {
        self.partition_verification_calls
            .lock()
            .unwrap()
            .push((partition, start, len));
        match *self.verified_partition.lock().unwrap() {
            Some((number, expected_start, expected_len))
                if number == partition && expected_start == start && expected_len == len =>
            {
                Ok(PathBuf::from("/dev/sda1"))
            }
            Some(_) => Err(PlatformError::parse(
                "the injected partition geometry does not match the authorized range",
            )),
            None => Err(PlatformError::not_supported(
                "the shared fake cannot verify a partition node",
            )),
        }
    }

    fn partition_device(&self, _disk: &Path, _number: u32) -> PlatformResult<PathBuf> {
        match &self.partition_device_reply {
            Some(path) => Ok(path.clone()),
            None => Err(PlatformError::not_supported("no partitions")),
        }
    }
}

struct QueueCarrier {
    replies: CarrierReplies,
}

impl crate::platform::Carrier for QueueCarrier {
    fn online_grow(
        &self,
        _request: &crate::platform::OnlineRequest,
    ) -> Launched<crate::platform::PlatformResult<crate::platform::OnlineReport>> {
        match self.replies.lock().unwrap().pop_front() {
            Some(reply) => reply,
            None => Launched::Started(Err(PlatformError::not_applicable(
                "the fake carrier script ran out of replies",
            ))),
        }
    }
}

impl crate::platform::HostEnvironment for FakePlatform {
    fn carrier(&self) -> PlatformResult<Option<Box<dyn crate::platform::Carrier>>> {
        match &self.carrier_replies {
            Some(replies) => Ok(Some(Box::new(QueueCarrier {
                replies: Arc::clone(replies),
            }))),
            None => Ok(None),
        }
    }

    fn create_directory_all(&self, _path: &Path) -> PlatformResult<()> {
        Ok(())
    }

    fn remove_directory(&self, path: &Path) -> PlatformResult<()> {
        self.removed.lock().unwrap().push(path.to_owned());
        Ok(())
    }

    fn remove_directory_tree(&self, path: &Path) -> PlatformResult<()> {
        self.removed.lock().unwrap().push(path.to_owned());
        Ok(())
    }

    fn temporary_directory(&self, _tag: &str) -> PlatformResult<PathBuf> {
        self.temp
            .clone()
            .ok_or_else(|| PlatformError::not_supported("no temp"))
    }
}

impl crate::platform::PlatformRole for FakePlatform {}

impl Platform for FakePlatform {}

/// 内存目标句柄：读写直接落在共享字节上。
struct FakeTarget {
    bytes: Arc<Mutex<Vec<u8>>>,
    identity: Option<Fingerprint>,
    fail_write_at: Arc<AtomicUsize>,
    fail_read_at: Arc<AtomicUsize>,
    fail_barrier_at: Arc<AtomicUsize>,
    events: Arc<Mutex<Vec<&'static str>>>,
    barriers: Arc<AtomicUsize>,
    writes: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
    block_rdev: Option<u64>,
}

impl TargetHandle for FakeTarget {
    fn path(&self) -> &Path {
        Path::new("memory")
    }

    fn len(&self) -> u64 {
        self.bytes.lock().unwrap().len() as u64
    }

    fn kind(&self) -> TargetKind {
        TargetKind::File
    }

    fn identity(&self) -> PlatformResult<Fingerprint> {
        self.identity.map_or_else(
            || {
                Err(PlatformError::not_supported(
                    "the fake target has no handle identity",
                ))
            },
            Ok,
        )
    }

    fn sector_size(&self) -> Option<u64> {
        Some(SECTOR as u64)
    }

    fn block_device_number(&self) -> Option<u64> {
        self.block_rdev
    }

    fn raw_fd(&self) -> Option<i32> {
        // 内存测试句柄不持有宿主描述符，不能被载体按继承方式转交。
        None
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> PlatformResult<usize> {
        let call = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_read_at.load(Ordering::SeqCst) == call {
            return Err(PlatformError::parse("injected target read failure"));
        }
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
        let call = self.writes.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_write_at.load(Ordering::SeqCst) == call {
            return Err(PlatformError::parse("injected rollback write failure"));
        }
        let mut bytes = self.bytes.lock().unwrap();
        let start = offset as usize;
        let end = start + buf.len();
        if end > bytes.len() {
            return Err(PlatformError::parse("write past the target"));
        }
        bytes[start..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn barrier(&mut self) -> PlatformResult<()> {
        let call = self.barriers.fetch_add(1, Ordering::SeqCst) + 1;
        self.events.lock().unwrap().push("target-barrier");
        if self.fail_barrier_at.load(Ordering::SeqCst) == call {
            return Err(PlatformError::parse("injected target barrier failure"));
        }
        Ok(())
    }

    fn refresh_partitions(&mut self) -> PlatformResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::OccupancyProbe;

    #[test]
    fn target_occupancy_must_be_configured_instead_of_defaulting_to_idle() {
        let platform = FakePlatform::default();
        assert!(
            platform.occupancy(Path::new("target")).is_err(),
            "未配置目标占用时不得默认空闲"
        );
        let platform = platform.with_occupancy(Occupancy::Idle);
        assert_eq!(
            platform
                .occupancy(Path::new("target"))
                .expect("显式配置的结论"),
            Occupancy::Idle
        );
    }

    #[test]
    fn content_occupancy_must_be_configured_instead_of_defaulting_to_idle() {
        let platform = FakePlatform::default();
        assert!(
            platform
                .content_occupancy_at(Path::new("image"), 0)
                .is_err()
        );
        let platform = platform.with_content_occupancy(Occupancy::Idle);
        assert_eq!(
            platform
                .content_occupancy_at(Path::new("image"), 0)
                .expect("显式配置的结论"),
            Occupancy::Idle
        );
    }

    #[test]
    fn partition_occupancy_must_be_configured_instead_of_defaulting_to_idle() {
        let platform = FakePlatform::default();
        assert!(
            platform
                .partition_occupancy(Path::new("/dev/sda"), 1)
                .is_err()
        );
        let platform = platform.with_partition_occupancy(Occupancy::Used {
            evidence: "held by dm-0".to_owned(),
        });
        assert!(matches!(
            platform
                .partition_occupancy(Path::new("/dev/sda"), 1)
                .expect("显式配置的结论"),
            Occupancy::Used { .. }
        ));
    }
}
