// Declaration order is the operation number in each embedded service.
registry! {
    widgets {
        Panel => "panel"(String,String,I32,I32,Bool) -> String,
        Beside => "beside"(String,String,I32) -> String,
        Menu => "menu"(Dynamic,I32,I32) -> String,
        Gauge => "gauge"(Number,I32) -> String,
        Chart => "chart"(Dynamic,String,I32,I32) -> String,
        Wire => "wireframe"(Dynamic,Dynamic,Number,Number,I32,I32) -> String,
    }
    screen {
        Info => "terminalInfo"() -> Dynamic,
        Open => "openScreen"(Bool) -> Bool,
        Draw => "drawFrame"(String) -> I32,
        Styled => "drawStyled"(String,Dynamic) -> I32,
        Read => "readEvent"(I32) -> Dynamic,
        Close => "closeScreen"() -> Bool,
    }
}
