// StereoImagerAudioUnit.swift
// SOTF Stereo Imager Audio Unit

import AVFoundation

public class StereoImagerAudioUnit: GenericRustAudioUnit {
    override public class var pluginType: String { "StereoImager" }
    override public class var pluginSubtype: String { "SOSi" }
    override public class var pluginName: String { "SOTF: Stereo Imager" }
    override public class var supportedChannelCapabilities: [NSNumber]? { [2, 2] }
}
