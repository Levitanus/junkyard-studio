#[cfg(test)]
mod tests {
    use crate::sources::{
        scrcpy::parse_phone_cameras,
        v4l2::{parse_camera_modes, parse_controls},
    };

    #[test]
    fn parses_discrete_camera_modes_and_fps() {
        let modes = parse_camera_modes(
            "[0]: 'MJPG' (Motion-JPEG, compressed)\n\tSize: Discrete 1920x1080\n\t\tInterval: Discrete 0.033s (30.000 fps)\n[1]: 'YUYV' (YUYV 4:2:2)\n\tSize: Discrete 640x480\n\t\tInterval: Discrete 0.033s (30.000 fps)\n",
        );
        assert_eq!(modes.len(), 2);
        assert_eq!(
            modes[0].caps(),
            "video/x-raw,format=YUY2,width=640,height=480,framerate=30/1"
        );
        assert_eq!(
            modes[1].caps(),
            "image/jpeg,width=1920,height=1080,framerate=30/1"
        );
    }

    #[test]
    fn maps_droidcam_yu12_mode_to_gstreamer_i420() {
        let mode = parse_camera_modes(
            "[0]: 'YU12' (Planar YUV 4:2:0)\n\tSize: Discrete 1920x1080\n\t\tInterval: Discrete 0.033s (30.000 fps)\n",
        )
        .remove(0);
        assert_eq!(
            mode.caps(),
            "video/x-raw,format=I420,width=1920,height=1080,framerate=30/1"
        );
    }

    #[test]
    fn parses_v4l2_integer_boolean_and_menu_controls() {
        let controls = parse_controls(
            "User Controls\n  brightness 0x00980900 (int) : min=-64 max=64 step=1 default=0 value=4 flags=has-min-max\n  white_balance_automatic 0x0098090c (bool) : default=1 value=1\n  power_line_frequency 0x00980918 (menu) : min=0 max=2 default=1 value=1 (50 Hz)\n\t\t0: Disabled\n\t\t1: 50 Hz\n\t\t2: 60 Hz\n",
        );
        assert_eq!(controls.len(), 3);
        assert_eq!(controls[0].value, 4);
        assert!(controls[1].boolean);
        assert_eq!(controls[2].menu.len(), 3);
    }

    #[test]
    fn parses_scrcpy_camera_list() {
        let cameras = parse_phone_cameras(
            "    --camera-id=0    (back, 4080x3072, fps={15, 24, 30}, zoom-range=[1, 10])\n",
        );
        assert_eq!(cameras.len(), 1);
        assert_eq!(cameras[0].id, 0);
        assert_eq!(cameras[0].fps, vec![15, 24, 30]);
        assert_eq!(cameras[0].max_zoom, 10.0);
    }
}
