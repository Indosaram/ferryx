Pod::Spec.new do |s|
  s.name           = 'FerryxMail'
  s.version        = '1.0.0'
  s.summary        = 'Attachments and the background refresh of the mail in the Ferryx app'
  s.license        = 'UNLICENSED'
  s.author         = 'Ferryx'
  s.homepage       = 'https://ferryx.dev'
  s.platforms      = { :ios => '16.4' }
  s.swift_version  = '5.9'
  s.source         = { git: '' }
  s.static_framework = true

  s.dependency 'ExpoModulesCore'

  s.source_files = '*.swift'
  s.pod_target_xcconfig = {
    'DEFINES_MODULE' => 'YES'
  }
end
