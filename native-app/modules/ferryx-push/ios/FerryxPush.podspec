Pod::Spec.new do |s|
  s.name           = 'FerryxPush'
  s.version        = '1.0.0'
  s.summary        = 'Encrypted alerts: registration, seal keys and taps'
  s.license        = 'UNLICENSED'
  s.author         = 'Ferryx'
  s.homepage       = 'https://ferryx.dev'
  s.platforms      = { :ios => '16.4' }
  s.swift_version  = '5.9'
  s.source         = { git: '' }
  s.static_framework = true

  s.dependency 'ExpoModulesCore'
  s.frameworks = 'UserNotifications', 'Security'

  s.source_files = '*.{h,swift}'
  s.pod_target_xcconfig = {
    'DEFINES_MODULE' => 'YES'
  }
end
