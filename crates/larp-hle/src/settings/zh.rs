//! Simplified Chinese localization for the in-game F10 settings menu.
//!
//! Activated automatically when:
//! 1. `LARP_OVERLAY_LANG` starts with `zh` (passed by the launcher from its UI language),
//! 2. `LARP_GAME_LANGUAGE` starts with `zh` (when `LARP_OVERLAY_LANG` is unset), or
//! 3. The host Windows user locale starts with `zh` (when neither override is set).

use std::sync::OnceLock;

use larp_game::settings::When;

fn is_zh_tag(tag: &str) -> bool {
    let t = tag.trim();
    t.len() >= 2 && t[..2].eq_ignore_ascii_case("zh")
}

/// Returns `true` when the F10 menu should be displayed in Chinese.
pub(super) fn enabled() -> bool {
    static ZH: OnceLock<bool> = OnceLock::new();
    *ZH.get_or_init(|| {
        if let Ok(val) = std::env::var("LARP_OVERLAY_LANG") {
            let trimmed = val.trim();
            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
                return is_zh_tag(trimmed);
            }
        }
        if let Some(locale) = crate::modules::kernel::game_language_override() {
            return is_zh_tag(locale);
        }
        #[cfg(windows)]
        {
            let mut buf = [0u16; 85];
            let len = crate::modules::kernel::GetUserDefaultLocaleName(
                buf.as_mut_ptr(),
                buf.len() as i32,
            );
            if len > 1 {
                let locale = String::from_utf16_lossy(&buf[..(len as usize - 1)]);
                return is_zh_tag(&locale);
            }
        }
        false
    })
}

/// Translates a setting's `(label, about)` by its key.
pub(super) fn setting(key: &str) -> Option<(&'static str, &'static str)> {
    Some(match key {
        // Picture page
        "resolution" => (
            "分辨率",
            "游戏输出分辨率：决定窗口大小、后备缓冲区与渲染目标尺寸。",
        ),
        "display_mode" => (
            "显示模式",
            "无边框：铺满屏幕且支持直接翻转与瞬切(默认)。窗口化：标准可移动窗口。游戏中可按 Alt+Enter 切换。",
        ),
        "hdr" => (
            "HDR10",
            "HDR10 输出 (BT.2020 PQ)。需先在 Windows 显示设置中开启 HDR，否则自动回退到 SDR。",
        ),
        "frame_rate" => (
            "帧率上限",
            "目标每秒帧数：控制游戏请求的帧间隔与游戏时钟最小步进。",
        ),
        "upscaler" => (
            "超分辨率",
            "画面超分方案：NVIDIA DLSS 或 AMD FSR (支持卡用 FSR 4，否则 FSR 3.1)；关闭则使用游戏自带渲染。",
        ),
        "upscaler_mode" => (
            "超分模式",
            "DLSS/FSR 渲染比例：原生 1.0 (仅 Series X)、超高质量 0.77、质量 0.67、平衡 0.58、性能 0.5、超级性能 0.33。",
        ),
        "upscaler_sharpening" => (
            "超分锐化",
            "超分画面锐化强度 (关至 1.0)：DLSS 下使用 RCAS/CAS，FSR 下使用自带 RCAS。",
        ),
        "upscaler_sharpener" => (
            "DLSS 锐化器",
            "DLSS 锐化滤镜：AMD RCAS (防振铃+降噪，默认) 或 AMD CAS (对比度自适应微对比度)。实时生效。",
        ),
        "ray_reconstruction" => (
            "光线重建",
            "使用 DLSS 对光追反射与阴影降噪。需要 nvngx_dlssd.dll，启动时配置空间滤波器。",
        ),
        "ray_regeneration" => (
            "光线再生",
            "使用 AMD FSR Ray Regeneration 对光追反射降噪。需要 AMD Radeon RX 9000 (RDNA 4) 和 FSR 超分；实时生效。",
        ),
        "frame_generation" => (
            "帧生成",
            "在游戏帧之间生成插帧 (2x 至 4x；FSR 为 2x；XeSS 在 N/A 卡为 2x)。需开启 DLSS/FSR/XeSS 超分。",
        ),
        "frame_generator" => (
            "帧生成器",
            "插帧后端：NVIDIA DLSS (RTX 40/50 或解锁器)、AMD FSR (任意显卡 2x) 或 Intel XeSS (重启生效)。",
        ),
        "reflex" => (
            "NVIDIA Reflex",
            "降低输入延迟：让驱动尽可能晚地提交每帧逻辑。增强模式还会锁定显卡最高频率 (仅 NVIDIA)。",
        ),
        "anti_lag" => (
            "AMD Anti-Lag 2",
            "在每帧游戏逻辑前按 AMD 驱动建议同步等待以降低延迟 (仅 AMD 显卡)。",
        ),
        "frame_warp" => (
            "Reflex 2 帧扭曲 (实验性)",
            "实验性：基于最新鼠标输入对已渲染帧进行视角重投影以降低延迟。",
        ),
        "texture_detail" => (
            "纹理细节",
            "控制游戏流式加载的纹理最高清晰度等级；较低选项可显著节省显存。",
        ),
        "depth_of_field" => (
            "景深",
            "实验性。关闭：移除景深模糊，画面全程保持清晰对焦。",
        ),
        "first_person" => (
            "第一人称视角",
            "在步行和驾驶时切换至第一人称视角。游戏中也可按 F7 快速切换 (仅 1.0.2.1)。",
        ),
        "vignette" => (
            "暗角",
            "实验性。关闭：不再压暗画面四角 (最终合成通道会略微变慢)。",
        ),
        "aim_vignette" => (
            "瞄准与高速暗角",
            "实验性 (仅 1.0.2.1)。关闭：瞄准或高速移动时不显示暗角，曝光也保持不变。",
        ),
        "dark_edges" => (
            "屏幕边缘压暗",
            "实验性 (部分支持)：若出现方块伪影请重新开启。关闭：不再压暗屏幕上下左右边缘。",
        ),
        "heat_haze" => (
            "热浪扭曲",
            "实验性。关闭：跳过热浪扭曲效果，同时保留天空与大气渲染。",
        ),
        "draw_scale" => (
            "绘制距离缩放",
            "缩放物体与草地细节距离；低于 100% 时提高小物体剔除，实时降低 CPU 绘制调用。",
        ),
        "crowd_density" => (
            "人群密度",
            "实时缩放环境行人生成密度 (0% 至 150%)，可降低 CPU AI 与渲染负载 (1.0.2.1)。",
        ),
        "traffic_density" => (
            "车流密度",
            "实时缩放道路与停放车辆生成密度 (0% 至 150%)，可降低 CPU 模拟与渲染负载 (1.0.2.1)。",
        ),
        "scaling_mode" => (
            "游戏原生渲染比例",
            "游戏自身渲染分辨率占输出尺寸的比例；开启 DLSS 或 FSR 时由超分接管。",
        ),
        "taa" => (
            "时间抗锯齿 (TAA)",
            "游戏自带时间抗锯齿：0 为关闭，大于 0 为开启 (游戏默认为 1)。",
        ),
        "motion_blur" => ("动态模糊", "游戏自带动态模糊开关。"),
        "motion_blur_limit" => (
            "动态模糊上限",
            "动态模糊的最大拖影长度上限 (游戏默认为 16)。",
        ),
        "motion_blur_scale" => (
            "动态模糊强度",
            "动态模糊强度系数，乘以模糊长度 (游戏默认为 1)。",
        ),
        "gamma" => (
            "伽马值",
            "画面伽马值，游戏默认 15 对应 2.4 (计算公式: 伽马 x 0.0533 + 1.6)。",
        ),
        "sync_interval" => (
            "垂直同步间隔",
            "每帧等待的显示器刷新次数；仅在帧率上限设为 0 时控制帧率。",
        ),

        // Untested page
        "desired_fps" => ("期望帧率", "游戏在帧率上限外保留的目标帧率 (未发现读取处)。"),
        "directional_shadow_quality" => ("太阳阴影质量", "太阳光方向阴影的质量等级。"),
        "global_illumination_quality" => ("全局光照质量", "全局光照 (GI) 的质量等级。"),
        "graphics_quality_preset" => ("画质预设编号", "游戏内部画质预设编号 (未发现读取处)。"),
        "lighting_quality" => ("光照质量", "场景光照渲染质量等级。"),
        "local_shadow_quality" => ("局部阴影质量", "局部光源阴影的质量等级。"),
        "mirror_quality" => ("镜面反射质量", "镜面反射渲染质量等级。"),
        "particle_quality" => ("粒子质量", "粒子特效渲染质量等级。"),
        "reflection_quality" => ("反射质量", "环境反射渲染质量等级。"),
        "subsurface_scatter_quality" => ("次表面散射", "次表面散射质量 (皮肤等材质)。"),
        "tessellation" => ("曲面细分", "曲面细分等级。"),
        "texture_quality" => ("纹理质量", "纹理质量等级 (未发现读取处)。"),
        "volumetrics_quality" => ("体积效果质量", "体积光、体积雾等效果质量。"),
        "water_quality" => ("水面质量", "水面渲染质量等级。"),
        "async_compute_enabled" => ("异步计算", "允许游戏在异步计算队列上执行任务。"),
        "alpha_transmission" => ("半透明透光", "薄表面透光质量 (树叶、布料等)。"),
        "bvh_quality" => ("光追结构质量", "光线追踪加速结构 (BVH) 质量等级。"),
        "damage_models_enabled" => ("损毁模型", "车辆与物体的损毁变形模型开关。"),
        "decal_quality" => ("贴花质量", "弹孔、痕迹等贴花渲染质量。"),
        "decoration_resolution_shift" => ("装饰纹理降级", "装饰纹理分辨率的 2 次幂降级偏移。"),
        "deepsurface_quality" => ("深层表面质量", "可变形表面质量 (雪地、泥地、沙地)。"),
        "directional_screen_space_shadow_quality" => ("太阳屏幕空间阴影", "太阳光屏幕空间阴影质量。"),
        "fur_display_quality" => ("毛发显示质量", "毛发渲染质量等级。"),
        "grass_lod" => ("草地细节距离", "草地渲染细节的距离缩放系数。"),
        "hair_gpu_memory_budget" => ("头发显存预算", "显卡上分配给头发渲染的显存预算。"),
        "hair_simulation_quality" => ("头发物理质量", "头发物理模拟质量等级。"),
        "lod_scale" => ("物体细节距离", "物体 LOD 细节距离缩放系数。"),
        "tex_lod_scale_global" => ("纹理距离 (全局)", "全局纹理细节距离缩放系数。"),
        "tex_lod_scale_mat_high" => ("纹理距离 (高精材质)", "高精度材质的纹理细节距离缩放。"),
        "tex_lod_scale_mat_med" => ("纹理距离 (中精材质)", "中等精度材质的纹理细节距离缩放。"),
        "tex_lod_scale_mat_low" => ("纹理距离 (低精材质)", "低精度材质的纹理细节距离缩放。"),
        "tex_lod_scale_buildings" => ("纹理距离 (建筑)", "建筑物的纹理细节距离缩放。"),
        "tex_lod_scale_objects" => ("纹理距离 (物体)", "场景物体的纹理细节距离缩放。"),
        "tex_lod_scale_hd" => ("纹理距离 (高清模型)", "高清模型的纹理细节距离缩放。"),
        "tex_lod_scale_orphan_hd" => ("纹理距离 (独立高清)", "无父级高清模型的纹理细节距离缩放。"),
        "tex_lod_scale_lod" => ("纹理距离 (远景)", "远景模型的纹理细节距离缩放。"),
        "tex_lod_scale_slod1" => ("纹理距离 (极远 1)", "极远模型 1 级纹理细节距离缩放。"),
        "tex_lod_scale_slod2" => ("纹理距离 (极远 2)", "极远模型 2 级纹理细节距离缩放。"),
        "tex_lod_scale_slod3" => ("纹理距离 (极远 3)", "极远模型 3 级纹理细节距离缩放。"),
        "tex_lod_scale_slod4" => ("纹理距离 (极远 4)", "极远模型 4 级纹理细节距离缩放。"),
        "small_cull_threshold" => ("小物体剔除阈值", "低于此尺寸的小物体将不再绘制。"),
        "max_tex_upgrades_per_frame" => ("每帧纹理升级上限", "流式加载器每帧最多升级的纹理数量。"),
        "texture_streaming_quality" => ("纹理流式质量", "纹理流式加载系统的质量等级。"),
        "lens_flares_screen_res_div_exponent" => ("镜头光晕分辨率", "镜头光晕分辨率相对屏幕的 2 次幂缩放。"),
        "ped_max_texture_quality" => ("人物纹理上限", "行人/角色纹理最高清晰度等级。"),
        "ped_prop_max_texture_quality" => ("人物道具纹理上限", "角色配饰道具纹理最高清晰度等级。"),
        "pom_quality" => ("视差遮挡质量", "视差遮挡贴图 (POM) 质量等级。"),
        "rt_directional_shadows" => ("光追太阳阴影", "太阳光的光线追踪阴影质量。"),
        "rt_local_shadows" => ("光追局部阴影", "局部光源的光线追踪阴影质量。"),
        "rt_lod_light_shadows" => ("光追远景灯光", "远景灯光的光线追踪阴影开关。"),
        "rt_dynamic_shadows" => ("光追动态阴影", "移动物体的光线追踪阴影开关。"),
        "shadow_alpha_shadow_quality" => ("半透明阴影质量", "半透明表面的阴影渲染质量。"),
        "shadow_alpha_tinted_shadows" => ("半透明彩色阴影", "半透明表面的染色阴影开关。"),
        "shadow_grass_shadows" => ("草地阴影", "草地阴影渲染质量等级。"),
        "shadow_long_shadows" => ("长阴影", "低角度长阴影开关。"),
        "shadow_particle_shadows" => ("粒子阴影", "粒子投射阴影开关。"),
        "shadow_soft_shadows" => ("柔和阴影", "柔和阴影过滤质量等级。"),
        "sharpen_intensity" => ("高级锐化强度", "高级设置中的第二锐化强度 (未发现读取处)。"),
        "ssro_sample_count" => ("屏幕空间采样数", "屏幕空间反射与遮挡的采样数量。"),
        "transfer_queues_enabled" => ("传输队列", "允许游戏使用专用传输队列。"),
        "tree_quality" => ("树木质量", "树木渲染质量等级。"),
        "tree_tessellation_enabled" => ("树木曲面细分", "树木曲面细分开关。"),
        "imposter_quality" => ("远景替代体质量", "远景平面替代体 (Imposter) 渲染质量。"),
        "vehicle_lod_bias" => ("载具细节偏移", "载具模型细节距离偏移值。"),
        "vehicle_max_texture_quality" => ("载具纹理上限", "载具最高纹理清晰度等级。"),
        "vehicle_hd_count" => ("高清载具数量", "同时保持高清细节的载具数量上限。"),
        "volumetrics_lighting_quality" => ("体积光照质量", "体积光/雾的光照计算质量。"),
        "volumetrics_raymarch_resolution_unclamped" => ("体积全分辨率步进", "不限制体积光线步进的分辨率。"),
        "water_lighting_quality" => ("水面光照质量", "水面光照渲染质量等级。"),
        "water_reflection_res_x" => ("水面反射宽度", "水面反射贴图宽度 (像素)。"),
        "water_reflection_res_y" => ("水面反射高度", "水面反射贴图高度 (像素)。"),
        "water_reflection_ssr" => ("水面屏幕空间反射", "水面屏幕空间反射 (SSR) 开关。"),
        "water_simulation_quality" => ("水面模拟质量", "水面物理模拟质量等级。"),
        "water_surface_wave_sim_quality" => ("水波模拟质量", "水面波浪动态模拟质量等级。"),
        "water_tessellation_quality" => ("水面曲面细分", "水面曲面细分质量等级。"),
        "weapon_max_texture_quality" => ("武器纹理上限", "武器最高纹理清晰度等级。"),
        "world_height_shadow_quality" => ("高度图阴影质量", "世界高度图阴影质量等级。"),
        "map_msaa" => ("地图多重采样", "小地图/大地图多重采样抗锯齿开关。"),
        "vrs_enabled" => ("可变速率着色 (VRS)", "可变速率着色开关。"),
        "timecycle_quality" => ("昼夜循环质量", "时间与天气过渡效果质量等级。"),
        "manual_mip_bias" => ("手动纹理偏移", "手动纹理 Mipmap 偏移 (负值更锐利，正值更模糊)。"),
        _ => return None,
    })
}

/// Translates a M&K binding's `(label, about)` by its `ControlMeta::key`.
pub(super) fn binding(key: &str) -> Option<(&'static str, &'static str)> {
    Some(match key {
        "MoveUp" => ("前进 / 油门 (左摇杆上)", "步行前进；开启键盘驾驶时为载具油门。"),
        "MoveDown" => ("后退 / 刹车 (左摇杆下)", "步行后退；开启键盘驾驶时为载具刹车/倒车。"),
        "MoveLeft" => ("左移 / 左转", "左摇杆向左。"),
        "MoveRight" => ("右移 / 右转", "左摇杆向右。"),
        "Sprint" => ("自动冲刺 (可选)", "可选专用冲刺键 (受冲刺模式控制)。默认无，因为 A 键已绑定 Shift/Enter。"),
        "RT" => ("射击 / 右扳机 (RT)", "右扳机 (步行射击，飞行器加油门)。"),
        "LT" => ("瞄准 / 左扳机 (LT)", "左扳机 (步行瞄准，飞行器减油门)。"),
        "A" => ("冲刺 / 确认 (A)", "Xbox A 键：经典方案下为冲刺、加速游泳、菜单确认 (默认 Shift, Enter)。"),
        "B" => ("换弹 / 取消 (B)", "Xbox B 键：经典方案下为换弹、菜单返回/取消 (默认 R, Backspace)。"),
        "X" => ("跳跃 / 近战 (X)", "Xbox X 键：经典方案下为跳跃/攀爬、船只跳跃、自动驾驶、车内切换武器 (默认 Space, X)。"),
        "Y" => ("上车 / 下车 (Y)", "Xbox Y 键：进入或离开载具。"),
        "LB" => ("武器轮 / 装备 (LB)", "Xbox 左肩键 (LB)。"),
        "RB" => ("掩体 / 车内射击 (RB)", "Xbox 右肩键 (RB)。"),
        "LS" => ("蹲伏 / 喇叭 (LS)", "左摇杆按下：经典方案下为蹲伏、载具喇叭、飞机起落架 (默认 Ctrl)。"),
        "RS" => ("向后看 (RS)", "右摇杆按下 (RS)。"),
        "Focus" => ("专注 / 特殊能力 (LS+RS)", "一键同时按下 LS + RS。"),
        "Menu" => ("暂停 / 菜单 (Start)", "打开暂停菜单。"),
        "View" => ("视角 / 地图 (View)", "切换镜头距离或打开地图 (默认 V, M)。"),
        "DpadUp" => ("方向键上 (手机)", "方向键上 / 打开手机。"),
        "DpadDown" => ("方向键下 (快捷导航)", "方向键下 / 快捷导航。"),
        "DpadLeft" => ("方向键左 (载具菜单)", "方向键左 / 载具菜单。"),
        "DpadRight" => ("方向键右 / 交互", "方向键右 / 场景交互 / 搭档菜单。"),
        "Handbrake" => ("驾驶手刹 (A)", "开启键盘驾驶时的陆地载具手刹 (船只仍保留 Space 跳跃)。"),
        "AircraftYawLeft" => ("飞机左偏航 (X)", "开启键盘驾驶时的飞行器左偏航 (Q 为偏航时 Space 触发 RB)。"),
        "AircraftYawRight" => ("飞机右偏航 (B)", "开启键盘驾驶时的飞行器右偏航 (默认 E；按 Delete 清除)。"),
        "Headlights" => ("载具车灯 (原生)", "原生 PC 车灯开关，不会触发低头 (需开启原生 PC 动作)。"),
        "QuickThrow" => ("快速投掷 / 引爆", "瞄准时快速投掷与引爆炸药 (需开启原生 PC 动作)。"),
        "SwitchShoulder" => ("切换左右肩 (瞄准)", "步行瞄准时切换左右肩视角而不跳跃 (需开启原生 PC 动作)。"),
        "Dive" => ("潜水下潜 (原生)", "游泳时的原生 PC 下潜按键 (需开启原生 PC 动作)。"),
        "VehicleAim" => ("载具内瞄准", "车/船内直接瞄准射击而不刹车或打开武器轮 (需开启原生 PC 动作)。"),
        "RightStickMouse" => ("鼠标 -> 右摇杆", "按住后用鼠标模拟平滑 360 度右摇杆 (撬锁/接线/钓鱼)。"),
        "LookUp" => ("右摇杆上 (小游戏)", "键盘模拟右摇杆向上 (撬锁/接线小游戏)。"),
        "LookDown" => ("右摇杆下 (小游戏)", "键盘模拟右摇杆向下 (撬锁/接线小游戏)。"),
        "LookLeft" => ("右摇杆左 (小游戏)", "键盘模拟右摇杆向左 (撬锁/接线小游戏)。"),
        "LookRight" => ("右摇杆右 (小游戏)", "键盘模拟右摇杆向右 (撬锁/接线小游戏)。"),
        _ => return None,
    })
}

/// Translates common option choice values into concise Chinese.
pub(super) fn choice(text: &str) -> String {
    match text {
        "default" => "默认".to_owned(),
        "on" => "开".to_owned(),
        "off" => "关".to_owned(),
        "off (title's)" => "关 (游戏自带)".to_owned(),
        "borderless" => "无边框".to_owned(),
        "windowed" => "窗口化".to_owned(),
        "native" => "原生".to_owned(),
        "ultra quality" => "超高质量".to_owned(),
        "quality" => "质量".to_owned(),
        "balanced" => "平衡".to_owned(),
        "performance" => "性能".to_owned(),
        "ultra performance" => "超级性能".to_owned(),
        "boost" => "增强".to_owned(),
        "low" => "低".to_owned(),
        "medium" => "中".to_owned(),
        "high" => "高".to_owned(),
        "very high" => "极高".to_owned(),
        "ultra" => "极致".to_owned(),
        "auto" => "自动".to_owned(),
        "auto (1.5s)" => "自动 (1.5秒)".to_owned(),
        "keys" => "键鼠图标".to_owned(),
        "xbox" => "Xbox 图标".to_owned(),
        "playstation" => "PlayStation 图标".to_owned(),
        "press Enter" => "按 Enter 确认".to_owned(),
        other => other.to_owned(),
    }
}

/// Chinese description of when a setting change takes effect.
pub(super) fn when_detail(when: When) -> String {
    match when {
        When::Now => "立即生效，无需重启游戏。".to_owned(),
        When::Reset => "立即生效 (游戏会重置当前渲染帧)。".to_owned(),
        When::Start(_) => "下次启动游戏时生效 (已保存到 settings.ini)。".to_owned(),
    }
}

/// Chinese short badge for the `WHEN_AT` column.
pub(super) fn when_short(when: When) -> &'static str {
    match when {
        When::Now => "立即生效",
        When::Reset => "立即(重置)",
        When::Start(_) => "下次启动",
    }
}
