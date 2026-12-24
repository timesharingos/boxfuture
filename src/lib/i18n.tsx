import { createContext, useContext, useEffect, useMemo, useState, type ReactNode } from "react";

export type Lang = "zh" | "en";

const STORAGE_KEY = "boxfuture.lang";

/** 中文原文 → 英文。用中文原文当 key，省去全站造 key 的成本。 */
const EN: Record<string, string> = {
  // 通用
  "关闭": "Close",
  "取消": "Cancel",
  "保存": "Save",
  "创建": "Create",
  "删除": "Delete",
  "编辑": "Edit",
  "刷新": "Refresh",
  "加载中…": "Loading…",
  "读取中": "Loading…",
  "操作": "Actions",
  "备注": "Note",
  "账户": "Account",
  "类型": "Type",
  "金额": "Amount",
  "状态": "Status",
  "月份": "Month",
  "日期": "Date",
  "项目": "Item",
  "供应商": "Vendor",
  "池": "Pool",
  "分级": "Level",
  "预算月": "Budget month",
  "规律": "Recurring",
  "一次性": "One-off",
  "—": "—",
  "规律预算": "Recurring",
  "一次性预算": "One-off",
  "全部": "All",

  // 导航
  "仪表盘": "Dashboard",
  "记一笔": "New Entry",
  "账本": "Ledger",
  "预算": "Budget",
  "未来义务": "Obligations",
  "账户管理": "Accounts",
  "报表": "Reports",
  "设置": "Settings",
  "权责发生制记账": "Accrual-based ledger",
  "已刷新": "Refreshed",
  "本月已结账": "This month is closed",
  "{{m}} 已结账": "{{m}} is closed",
  "{{m}} 规律总额": "{{m}} recurring total",
  "已自动结账": "Auto-closed periods",
  "{{m}}：规律结余结转至一次性预算 合计 {{x}}":
    "{{m}}: recurring surplus carried to one-off, total {{x}}",
  "初始化失败：": "Failed to initialize: ",

  // 仪表盘
  "{{m}} 规律可用": "{{m}} recurring available",
  "{{n}} 个逻辑账户": "{{n}} accounts",
  "一次性余额": "One-off balance",
  "结算至 {{m}} · 含未结账月份的预计结转":
    "Settled to {{m}} · includes projected carry-over of open months",
  "结算至 {{m}} · 未结账月份按模拟月结（当前月按已兑现比例）":
    "Settled to {{m}} · open months use simulated close (current month at its realized ratio)",
  "未来 12 月刚性义务": "Fixed obligations (next 12 months)",
  "含尾款与计提 {{n}} 笔": "{{n}} unpaid balances & accruals",
  "超前消费能力": "Spending headroom",
  "可支配 {{a}} − 义务 − 安全垫 {{b}}": "Available {{a}} − obligations − cushion {{b}}",
  "账户预算": "Account budgets",
  "查看预算 →": "View budget →",
  "已用 {{a}} / {{b}}": "Used {{a}} / {{b}}",
  "还没有账户": "No accounts yet",
  "到「账户」页添加一个逻辑账户": "Add one on the Accounts page",
  "未来 12 月资金需求": "Cash needed in the next 12 months",
  "明细 →": "Details →",
  "暂无未来义务": "No future obligations",
  "待付义务": "Unpaid obligations",
  "全部 →": "All →",
  "到期月": "Due month",
  "未付": "Unpaid",
  "没有待付义务": "No unpaid obligations",
  "期货尾款与计提会出现在这里": "Futures balances and accruals appear here",

  // 账本
  "起始月": "From month",
  "结束月": "To month",
  "全部类型": "All types",
  "全部账户": "All accounts",
  "搜索": "Search",
  "项目 / 备注 / 理由": "Item / note / reason",
  "{{n}} 条（最多 400）": "{{n}} rows (max 400)",
  "没有交易记录": "No transactions",
  "从「记一笔」开始": "Start with “New Entry”",
  "现货": "Spot",
  "期货订单": "Futures order",
  "尾款支付": "Balance payment",
  "尾款核销": "Balance settlement",
  "展期": "Roll over",
  "取消订单": "Cancel order",
  "计提": "Accrual",
  "计提核销": "Accrual settlement",
  "收入": "Income",
  "转账": "Transfer",
  "冲销": "Reversal",
  "隐藏冲销": "Hide reversals",
  "只显示冲销": "Reversals only",
  "期初": "Opening",
  "预算注入": "Budget injection",
  "月结": "Month close",
  "规律预算注入": "Recurring budget injection",
  "预计": "projected",
  "虚拟": "virtual",
  "正常": "Normal",
  "已冲销": "Reversed",
  "部分冲销": "Partially reversed",
  "已核销": "Settled",
  "计提中": "Accruing",
  "已作废": "Void",
  "已被重结覆盖": "Superseded",
  "待付": "Unpaid",
  "已付": "Paid",
  "已取消": "Cancelled",
  "已冻结": "Frozen",

  // 交易详情
  "定金账户": "Deposit account",
  "尾款账户": "Balance account",
  "定金预算池": "Deposit pool",
  "尾款预算池": "Balance pool",
  "现金日": "Cash date",
  "权责日": "Accrual date",
  "原币": "Original",
  "汇率": "FX rate",
  "订单明细": "Order items",
  "名称": "Name",
  "数量": "Qty",
  "单价": "Unit price",
  "小计": "Subtotal",
  "费用": "Fee",
  "商品": "Item",
  "预算分录": "Budget postings",
  "影响": "Effect",
  "无预算影响": "No budget effect",
  "现金流": "Cash flow",
  "暂无现金流动": "No cash movement",
  "未付义务": "Unpaid obligation",
  "冻结": "Freeze",
  "解冻": "Unfreeze",
  "核销": "Settle",
  "支付": "Pay",
  "附件": "Attachments",
  "+ 添加附件": "+ Add attachment",
  "支持订单截图、商品链接截图、PDF": "Order screenshots, links, PDF",
  "关联事件（审计）": "Related events (audit)",

  // 冲销 / 支付 / 核销 / 展期 / 取消
  "冲销金额": "Reversal amount",
  "实际退款金额": "Refund amount",
  "冲销日期": "Reversal date",
  "冲销理由": "Reason",
  "确认冲销": "Confirm reversal",
  "本次支付金额": "Amount paid",
  "支付日期": "Payment date",
  "确认支付": "Confirm payment",
  "新的尾款金额": "New balance amount",
  "核销日期": "Settlement date",
  "确认核销": "Confirm settlement",
  "新的尾款月": "New due month",
  "操作日期": "Date",
  "确认展期": "Confirm rollover",
  "取消原因": "Cancellation reason",
  "自己取消": "Cancelled by me",
  "商家跳票 / 违约": "Vendor default",
  "退款金额": "Refund amount",
  "取消日期": "Cancellation date",
  "确认取消": "Confirm cancellation",

  // 记一笔
  "即时消费或未来一次性": "Immediate or future one-off",
  "定金 + 尾款，锁定未来月": "Deposit + balance, locks a future month",
  "估算占位，后续核销": "Estimate first, settle later",
  "账户间、池间划转": "Between accounts / pools",
  "外部资金流入": "External inflow",
  "账户初始余额": "Opening balance",
  "当前预算": "Current budget",
  "左：规律可用 · 右：一次性余额": "Left: recurring available · right: one-off",
  "规则提示": "Rules",
  "必填项未填会直接拒绝保存（硬性阻断）。": "Missing required fields block the save.",
  "未来月会被预先锁定，影响当月的结转。": "Future months are locked in advance and affect carry-over.",
  "冲销与退款一律回到一次性预算。": "Reversals and refunds always go to the one-off pool.",
  "一次性预算不能转回规律预算。": "One-off budget can never move back to recurring.",
  "请选择账户": "Select an account",
  "金额必须大于 0": "Amount must be greater than 0",
  "保存现货": "Save spot",
  "保存中…": "Saving…",
  "定金": "Deposit",
  "订单总额": "Order total",
  "尾款月": "Balance month",
  "原币种": "Currency",
  "原币金额 / 汇率": "Original amount / rate",
  "商品明细 / 额外费用（可选）": "Items / extra fees (optional)",
  "+ 商品": "+ Item",
  "+ 费用": "+ Fee",
  "不填明细时以「订单总额」为准；填了明细则由明细求和。":
    "Leave empty to use “Order total”; otherwise items are summed.",
  "创建订单": "Create order",
  "计提金额": "Estimated amount",
  "锁定月份": "Lock to month",
  "计提理由": "Reason",
  "保存计提": "Save accrual",
  "转出": "From",
  "转入": "To",
  "保存转账": "Save transfer",
  "规律收入": "Regular income",
  "一次性收入": "One-off income",
  "进入预算池": "Into pool",
  "来源 / 标题": "Source / title",
  "保存收入": "Save income",
  "保存期初": "Save opening",
  "负数为期初欠款": "Negative = opening debt",

  // 预算页
  "上一月": "Prev",
  "下一月": "Next",
  "手动结账": "Close month",
  "重开该月": "Reopen",
  "规律额度合计": "Total recurring quota",
  "规律已用": "Recurring used",
  "规律剩余": "Recurring left",
  "一次性余额合计": "Total one-off",
  "规律额度": "Recurring quota",

  "规律可用": "Recurring available",
  "一次性流入": "One-off in",
  "一次性流出": "One-off out",
  "一次性余额（结算至该月）": "One-off balance (settled)",
  "改额度": "Edit quota",
  "超支": "Over budget",
  "改动": "Change",
  "结转规则": "Carry-over rule",
  "月末自动结账：每个账户的「规律可用」会整体转入同账户的一次性预算（正数增加、负数扣减），规律预算按月重置到额度。已结账月份默认锁定，如需补录请使用「重开该月」。":
    "At month end every account's remaining recurring budget moves into its one-off pool (positive adds, negative deducts), and recurring resets to the quota. Closed months are locked; use “Reopen” to backfill.",
  "{{m}} 已结账；新增交易会被拒绝，需先在「预算 → 重开该月」里重开该月。":
    "{{m}} is closed; new entries are rejected until you reopen it from Budget → Reopen.",
  "修改规律额度 · {{name}}": "Edit recurring quota · {{name}}",
  "已设置：自 {{m}} 起额度为 {{x}}": "Saved: quota {{x}} starting {{m}}",
  "修改从下个月起生效：当前选择的 {{m}} 额度不变，新额度自 {{n}} 开始计算。同一个生效月份再次修改会直接覆盖。":
    "Changes apply from next month: {{m}} keeps its quota, the new amount starts {{n}}. Editing the same effective month again overwrites it.",
  "自 {{m}} 起的规律额度": "Recurring quota from {{m}}",
  "后续月份沿用，直到再次修改": "Applies to later months until changed again",
  "没有账户": "No accounts",
  "← 上一月": "← Prev",
  "下一月 →": "Next →",
  "（预计）": "(projected)",
  "规律预算注入 · {{name}}": "Recurring budget injection · {{name}}",

  // 未来义务
  "未来 12 个月资金需求": "Cash needed in the next 12 months",
  "合计 {{x}}": "Total {{x}}",
  "义务清单": "Obligations",
  "未结清": "Open",
  "{{n}} 笔": "{{n}} items",
  "没有义务记录": "No obligations",
  "期货尾款与计提会自动出现在这里": "Futures balances and accruals show up here automatically",
  "按月汇总": "By month",
  "期货尾款": "Futures balance",
  "核销计提 · {{m}}": "Settle accrual · {{m}}",
  "原计提 {{x}}（锁定在 {{m}}）。核销会先释放这笔估计值，再按实际金额生成一笔现货交易（占用计数器、按实际金额判分级）。":
    "The accrual of {{x}} (locked in {{m}}) is released first, then a real spot entry is created for the actual amount (counts toward the level counter).",
  "实际金额": "Actual amount",
  "实际发生的预算池": "Actual pool",
  "发生日期": "Date",
  "应付 {{a}}，已付 {{b}}，未付 {{c}}": "Due {{a}}, paid {{b}}, unpaid {{c}}",
  "原预估 {{a}}，已付 {{b}}": "Estimated {{a}}, paid {{b}}",
  "差额 {{x}} 将按原预算池从 {{m}} 调整（若该月已结账则记入当前月）。":
    "The difference {{x}} is adjusted in {{m}} on the same pool (or the current month if closed).",
  "原尾款月 {{a}}，金额 {{b}}": "Original due month {{a}}, amount {{b}}",
  "展期会生成「释放原月 + 锁定新月」两条分录，并计入平均延期天数；不可冲销，只能反向展期。":
    "Rolling over posts two entries (release old month, lock new month) and counts toward the average extension days; it cannot be reversed, only rolled forward again.",
  "取消会计入跳票率统计（自己取消与商家违约都算「未按最初约定」）。":
    "Cancellations count toward the default rate (self-cancelled and vendor defaults both count as “not as originally agreed”).",
  "冲销不修改原记录：它会追加一条反向事件。退款一律进入一次性预算；超过原金额的部分会自动作为一笔新支出。计数器会同时恢复。":
    "Reversal never edits the original: it appends a counter-event. Refunds go to the one-off pool; any excess becomes a new expense. The counter is restored too.",
  "原交易 {{x}}": "Original {{x}}",
  "没钱退回时填 0": "Use 0 if no money came back",
  "应付": "Due",
  "新的尾款金额（不能低于已付）": "New balance amount (not below paid)",

  // 账户
  "逻辑账户内部包含两个资金池：规律（每月重置）与一次性（不可再生）":
    "Each account has two pools: recurring (resets monthly) and one-off (non-renewable).",
  "+ 新建账户": "+ New account",
  "{{m}} 规律额度": "{{m}} recurring quota",
  "已归档": "Archived",
  "归档": "Archive",
  "恢复": "Restore",
  "关于归档": "About archiving",
  "归档的账户不再参与月结与统计，但历史记录完整保留。已归档账户不能新建交易。":
    "Archived accounts stop participating in month close and reports, but keep their full history. They cannot receive new entries.",
  "账户 ID": "Account ID",
  "账户 ID 可用于邮件的 account 字段；多个未归档账户同名时请直接填 ID；已归档账户不能记账。":
    "The account ID can be used in an email's account field; use the ID directly when multiple active accounts share a name; archived accounts cannot receive entries.",
  "新建逻辑账户": "New account",
  "{{m}} 起的规律预算": "Recurring budget from {{m}}",
  "创建当月即刻生效；0 表示不使用规律预算": "Effective from the creation month; 0 means no recurring budget",
  "初始一次性预算": "Initial one-off budget",
  "正数为期初余额，负数为期初欠款": "Positive = opening balance, negative = opening debt",
  "请输入账户名称": "Enter an account name",
  "账户已创建": "Account created",
  "已保存": "Saved",
  "编辑账户": "Edit account",
  "排序": "Sort order",
  "银行卡": "Bank card",
  "现金": "Cash",
  "储备": "Reserve",
  "投资": "Investment",
  "信用": "Credit",

  // 表单细节
  "如：日常卡": "e.g. Daily card",
  "选择账户…": "Select account…",
  "买的是什么": "What did you buy",
  "是否急用 / 能等多久": "Urgency / how long you can wait",
  "分级：": "Level: ",
  "本次将升级为中等": "this one will be upgraded to Medium",
  "本月已用 {{a}}/{{b}}": "Used this month {{a}}/{{b}}",
  "请先创建账户": "Create an account first",
  "到「账户」页添加逻辑账户后才能记账": "Add an account on the Accounts page before recording",
  "已记账": "Saved",
  "（分级已自动升级）": " (level auto-upgraded)",
  "预算归属月": "Budget month",
  "默认 {{m}}；选择未来月即为「未来现货」，会预先锁定该月预算":
    "Defaults to {{m}}; picking a future month makes it a future spot and locks that month's budget",
  "分级覆盖": "Level override",
  "自动判定": "Auto",
  "订单总额（由明细汇总）": "Order total (from items)",
  "尾款 {{x}} 将锁定于此月": "Balance {{x}} will be locked to this month",
  "本位币": "Base currency",
  "定金（{{a}} · 下单月扣）": "Deposit ({{a}} · charged in order month)",
  "尾款（{{a}} · {{m}} 锁定）": "Balance ({{a}} · locked to {{m}})",
  "订单已建立，尾款 {{x}} 已锁定 {{m}}": "Order created; balance {{x}} locked to {{m}}",
  "已计提 {{x}}，锁定 {{m}}": "Accrued {{x}}, locked to {{m}}",
  "请选择尾款账户": "Select a balance account",
  "订单总额必须大于 0": "Order total must be greater than 0",
  "定金不能超过总额": "Deposit cannot exceed the total",
  "转账已记录": "Transfer recorded",
  "收入已记录": "Income recorded",
  "期初余额已记录": "Opening balance recorded",
  "一次性预算不可转回规律预算（不可再生资源不得再生）。":
    "One-off budget cannot move back to recurring.",
  "运费/手续费": "Shipping / fee",
  "商品名": "Product name",
  "下单日": "Order date",
  "截单日": "Order deadline",
  "供应商 / 会社": "Vendor / company",
  "可留空，输入后自动建档": "Optional; saved as a vendor automatically",
  "定金为 0 则全额锁定尾款月": "0 deposit locks the whole amount to the balance month",
  "如：某某 1/7 限定手办": "e.g. some 1/7 limited figure",
  "收入类型": "Income type",
  "一次性收入只能进一次性预算": "One-off income can only go to the one-off pool",

  // 账本细节
  "同定金账户": "Same as deposit",
  "未收付": "Not settled",
  "使用时长": "Usage period",
  "{{n}} 个月": "{{n}} months",
  "核销尾款（改预估金额）": "Settle balance (change estimate)",
  "已展期到 {{m}}": "Rolled over to {{m}}",
  "已解冻": "Unfrozen",
  "附件已添加": "Attachment added",
  "图片/PDF": "Image / PDF",
  "支付已记录（仅影响现金流，预算已锁定）": "Payment recorded (cash flow only; budget already locked)",
  "核销完成，预算已重算": "Settled; budget recalculated",
  "订单已取消，未付锁定已释放": "Order cancelled; unpaid lock released",
  "冲销完成": "Reversal done",
  "额度变更历史（生效月份）": "Quota history (effective month)",
  "生效月份": "Effective month",
  "每月额度": "Monthly quota",
  "暂无额度记录": "No quota records",
  "修改额度从下个月生效；同一生效月份重复修改会覆盖前一次。":
    "Quota changes apply from next month; repeating an edit for the same effective month overwrites it.",
  "预算分配": "budget allocation",
  "每月初系统会把该账户的规律预算注入本月额度（相当于「本月第一笔可支配额」）。它属于":
    "At the start of each month the recurring budget is injected as this month's allowance (your \"first spendable amount\"). It is a ",
  "，不是收入——不计入利润表与现金流量表；月末未花完的部分会结转进一次性预算。":
    ", not income — it never appears in P&L or cash flow. Whatever is left at month end carries into the one-off pool.",
  "冲销不修改原记录：它会追加一条反向事件。退款一律进入":
    "Reversal never edits the record: it appends a counter-event. Refunds always go to the ",
  "；超过原金额的部分会自动作为一笔新支出。计数器会同时恢复。":
    "; anything above the original amount becomes a new expense. The counter is restored too.",
  "支付尾款 · {{m}}": "Pay balance · {{m}}",
  "应付 {{a}}，已付 {{b}}，未付": "Due {{a}}, paid {{b}}, unpaid",
  "退回一次性预算，可为 0": "Goes to the one-off pool; 0 allowed",
  "原因": "Reason",

  // 补全：分级标签（数据库里的中文）
  "刚需": "Essential",
  "小额": "Small",
  "中等": "Medium",
  "大额": "Large",
  "设备": "Equipment",
  "信用/负债": "Credit / debt",
  "期货": "Futures",
  "尾款": "Balance",

  // 补全：表单/报表/设置
  "采购必要性": "Necessity",
  "消费理由": "Reason",
  "时效性": "Urgency",
  "市场均价": "Market price",
  "预期使用效果": "Expected benefit",
  "预期目的": "Purpose",
  "预算池": "Pool",
  "定金从哪个账户扣": "Which account the deposit is charged to",
  "尾款从哪个账户扣": "Which account the balance is charged to",
  "可未来月，用于预估运费/关税等": "Can be a future month, e.g. estimated shipping/tax",
  "修改": "Change",
  "从下个月起生效": "takes effect next month",
  "：当前选择的 {{m}} 额度不变，新额度自 {{n}} 开始计算。同一个生效月份再次修改会直接覆盖。":
    ": {{m}} keeps its quota; the new amount starts {{n}}. Editing the same effective month again overwrites it.",
  "订单": "Orders",
  "订单数": "Orders",
  "总额": "Total",
  "平均延期": "Avg. delay",
  "跳票率": "Default rate",
  "展期 + 取消 + 违约 / 订单总数": "rolled over + cancelled + defaulted / total orders",
  "暂无期货订单": "No futures orders yet",
  "按月": "By month",
  "按供应商": "By vendor",
  "按账户": "By account",
  "预测": "Forecast",
  "实时预测": "Live forecast",
  "该月尚未开始，以下数字由「模拟月结」推算":
    "This month hasn't started; the figures below come from the simulated close",
  "已兑现 {{a}} / 额度 {{b}}": "Realized {{a}} / quota {{b}}",
  "欠兑现 {{x}}": "Owed {{x}}",
  "构成": "Breakdown",
  "收入合计": "Total income",
  "支出合计": "Total expense",
  "支出": "Expense",
  "净额": "Net",
  "现金流入": "Cash in",
  "现金流出": "Cash out",
  "净现金流": "Net cash flow",
  "流入": "In",
  "流出": "Out",
  "额度": "Quota",
  "已用": "Used",
  "可用": "Available",
  "使用率": "Usage",
  "没有数据": "No data",
  "明细": "Details",
  "起": "From",
  "止": "To",
  "权责发生制：期货下单日确认全额，计提核销日确认":
    "Accrual basis: futures are recognized in full on order date; accruals on settlement date",
  "预算执行报告对比实际权责支出与「规律额度 + 一次性可用额」；超支行会标红。":
    "Compares actual accrual spending against “recurring quota + available one-off”; overspent rows are red.",
  "本月剩余规律额度": "Recurring left this month",
  "未来 12 月刚性义务分布": "Fixed obligations over the next 12 months",
  "可超前消费": "Spending headroom",
  "计算口径": "Calculation basis",
  "可超前消费 = 可支配总资产 − 刚性义务 − 安全垫 =":
    "Headroom = available assets − obligations − cushion =",
  "安全垫可在「设置」中调整。": "The cushion can be changed in Settings.",
  "预算参数": "Budget settings",
  "安全垫（元）": "Safety cushion (CNY)",
  "计算「超前消费能力」时保留的安全余量": "Reserve kept when computing spending headroom",
  "未来义务预测月数": "Forecast months",
  "仪表盘与平摊表展示的月数": "How many months the dashboard and schedule show",
  "单个附件大小上限（MB）": "Attachment size limit (MB)",
  "数据": "Data",
  "数据库位置": "Database location",
  "数据版本": "Data version",
  "当前数据版本": "Current data version",
  "迁移历史": "Migration history",
  "暂无迁移记录": "No migrations recorded",
  "stateversion 是数据模型的版本号：每次升级自动迁移并记录一行，升级前会把数据库备份到同目录的 .pre-migration-时间 文件。":
    "stateversion is the data-model version: each upgrade migrates automatically and records a row, backing up the database to a sibling .pre-migration-<time> file first.",
  "导出备份": "Export backup",
  "备份已导出": "Backup exported",
  "备份为 SQLite 快照；附件位于同目录的 attachments 文件夹，需要一并复制。所有交易均为追加式存储，不会物理删除。":
    "The backup is a SQLite snapshot; attachments live in the sibling attachments folder and should be copied too. All entries are append-only and never physically deleted.",
  "消费分级（只读）": "Spending levels (read-only)",
  "必填项": "Required fields",
  "区间（元）": "Range (CNY)",
  "月度次数": "Monthly limit",
  "限额": "Limit",
  "账本原则": "Ledger principles",
  "币种": "Currencies",
  "首版以人民币为本位币；外币金额仅作为订单元数据记录，汇率手工填写。":
    "CNY is the base currency; foreign amounts are order metadata with a manually entered FX rate.",
  "已重开该月，可补录交易": "Month reopened; you can backfill entries",
  "计提已核销，生成一笔真实现货交易": "Accrual settled; a real spot entry was created",
  "取消期货订单": "Cancel futures order",
  "展期尾款": "Roll over balance",
  "-": "-",
  "合计": "Total",
  "已付 {{a}} / {{b}}": "Paid {{a}} / {{b}}",
  "月末自动结账：每个账户的「规律可用」会整体转入同账户的一次性预算（正数增加、负数扣减），规律预算按月重置到额度。已结账月份默认锁定，如需补录请使用「重开上月」。":
    "At month end every account's remaining recurring budget moves into its one-off pool (positive adds, negative deducts), and recurring resets to the quota. Closed months are locked; use “Reopen” to backfill.",
  "交易只追加，修改通过冲销 / 核销 / 展期等反向事件完成。":
    "Entries are append-only; corrections happen through reversal / settlement / roll-over events.",
  "规律预算按月重置，结余自动转入一次性预算。":
    "Recurring budget resets monthly; the surplus moves to the one-off pool.",
  "一次性预算不可再生，不能转回规律预算。":
    "One-off budget never renews and cannot move back to recurring.",
  "已结账月份锁定，补录需先「重开上月」。":
    "Closed months are locked; reopen the month before backfilling.",
  "预算释放（退款 / 冲销）一律回到一次性预算。":
    "Budget releases (refunds / reversals) always land in the one-off pool.",
  "额外成本先扣一次性，不足再扣规律预算（规律可为负）。":
    "Extra costs hit the one-off pool first, then recurring (which may go negative).",
  "消费分级按金额自动判定，必填项未填无法保存。":
    "Spending level is derived from the amount; missing required fields block saving.",
  "{{code}} {{name}}（{{n}} 位小数）": "{{code}} {{name}} ({{n}} decimals)",
  "人民币": "Chinese Yuan",
  "日元": "Japanese Yen",
  "美元": "US Dollar",
  "欧元": "Euro",
  "英镑": "Pound Sterling",
  "其他": "Other",

  // 预算兑现
  "兑现": "Realize",
  "规律预算到账，计入现金流": "Recurring budget arriving, counted as cash flow",
  "规律预算在月初记为「应收」收入；这里记录它真正到账的部分。兑现只进现金流，不改变可花额度，累计不能超过当月额度，少兑现的部分算「欠兑现」。":
    "The recurring quota is booked as receivable income at month start; this records the part that actually arrived. Realization only affects cash flow — spendable budget is unchanged — and the total may not exceed the month's quota. Anything unrealized counts as “owed realization”.",
  "要兑现哪个月的规律预算": "Which month's recurring budget",
  "本月剩余可兑现 {{x}}": "Still realizable this month: {{x}}",
  "到账日期": "Arrival date",
  "额度 {{q}} · 已兑现 {{r}} · 未兑现 {{u}}": "Quota {{q}} · realized {{r}} · outstanding {{u}}",
  "超出剩余可兑现额度": "Exceeds the remaining realizable amount",
  "填入剩余额度": "Fill remaining",
  "保存兑现": "Save realization",
  "兑现已记录": "Realization recorded",
  "兑现金额": "Amount realized",
  "撤回兑现": "Undo realization",
  "已撤回该笔兑现": "Realization undone",
  "预算兑现": "Budget realization",
  "兑现撤回": "Realization undone",
  "预算兑现比例": "Realization rate",
  "已兑现": "Realized",
  "欠兑现": "Owed",
  "兑现比例": "Realization rate",
  "规律预算在月初记为应收收入；兑现是它的实际到账，累计不超过当月额度。欠兑现 = 额度 − 已兑现，按月清零。":
    "The recurring quota is booked as receivable income at the start of the month; realization is what actually arrived, capped at that month's quota. Owed = quota − realized, reset every month.",

  // 通行证
  "通行证": "Passes",
  "通行证是一组周期计提：创建后把本月剩余的发生日一次性占位（未核销前一直锁着预算），实际金额再通过核销录入。适合每天饭费这类基础账本。":
    "A pass is a set of scheduled accruals: on creation it reserves every remaining occurrence this month (budget stays locked until settled), and actual amounts are recorded through settlement. Good for daily basics like meals.",
  "+ 新建通行证": "+ New pass",
  "新建通行证": "New pass",
  "生效中": "Active",
  "已暂停": "Paused",
  "暂停": "Pause",
  "已删除通行证，已生成的计提保留": "Pass deleted; generated accruals were kept",
  "启用": "Enable",
  "每 N 天": "Every N days",
  "每天": "Daily",
  "每周 {{d}}": "Weekly on {{d}}",
  "每 {{n}} 天": "Every {{n}} days",
  "每月 {{d}} 号": "Monthly on the {{d}}",
  "周一": "Mon",
  "周二": "Tue",
  "周三": "Wed",
  "周四": "Thu",
  "周五": "Fri",
  "周六": "Sat",
  "周日": "Sun",
  "每次": "Each",
  "起始日": "Start date",
  "本月已生成 {{n}} 笔，共 {{x}}": "{{n}} generated this month, {{x}} total",
  "还没有通行证": "No passes yet",
  "点右上角新建一个": "Create one in the top-right corner",
  "如：饭费": "e.g. Meals",
  "请填写通行证名称": "Enter a pass name",
  "请选择每周几": "Select at least one weekday",
  "每次金额": "Amount per occurrence",
  "周期": "Schedule",
  "每周几": "Weekday",
  "可多选": "Multiple allowed",
  "每几天一次": "Every N days",
  "1～366": "1–366",
  "每月几号": "Day of month",
  "可填多个，用逗号分隔；当月没有该日时夹到月末":
    "Comma-separated; if the month lacks that day it clamps to month end",
  "通行证已创建，本月剩余发生日已生成计提":
    "Pass created; accruals generated for the remaining days of this month",
  "创建后立即生成本月剩余的发生日（从今天开始，不补过去）；之后每个月进入时自动生成整月。暂停或删除只停模板，已生成的计提保留，可在「未来义务」里核销。":
    "On creation, every remaining occurrence this month is generated (starting today, no backfill); each later month is generated in full when it begins. Pausing or deleting only stops the template — generated accruals are kept and can be settled from Obligations.",

  // 聚合录入（DWIM）
  "聚合录入": "Aggregate Entry",
  "聚合录入：按正常方式逐条录入并打一个临时 tag，提交只进入缓冲、不写库；相同语义（类型 / 日期 / 临时 tag / 账户 / 池等）的缓冲行会实时聚合。确认后才会写成正式交易：项目描述为「日期 · tag · 账户 · 池」，原始明细进备注。":
    "Aggregate Entry: enter lines one by one with a temporary tag; submitting only adds them to a buffer (nothing is written). Lines with the same semantics (type / date / tag / account / pool, etc.) are grouped live. Only after you confirm are they written as real transactions: the title is “date · tag · account · pool” and the original details go into the note.",
  "临时 tag": "Temporary tag",
  "只用于聚合索引和最终项目描述；内转账会在确认时直接丢弃":
    "Used only as the grouping key and in the final title; the “Internal transfer” tag is discarded on confirm",
  "内转账": "Internal transfer",
  "正在编辑缓冲行；提交会更新它，不会写库": "Editing a buffered line; submitting updates it without writing to the ledger",
  "取消编辑": "Cancel editing",
  "缓冲 · 实时聚合": "Buffer · live aggregation",
  "清空缓冲": "Clear buffer",
  "确认入库": "Confirm & write",
  "缓冲为空": "Buffer is empty",
  "先在左边录入几条，再回来确认": "Add a few lines on the left first",
  "{{n}} 笔 · 合计 {{x}}": "{{n}} lines · total {{x}}",
  "草稿，不写入": "Draft, not written",
  "自动分级：{{l}}": "Auto level: {{l}}",
  "该聚合交易自动进入「{{l}}」，需要补填：": "This aggregated entry is graded “{{l}}” and needs:",
  "已更新缓冲行": "Buffered line updated",
  "已加入缓冲（尚未写入账本）": "Added to buffer (not written yet)",
  "确定清空缓冲？不会写入任何交易。": "Clear the buffer? Nothing will be written to the ledger.",
  "确认清空": "Clear",
  "内转账只是草稿，已丢弃": "Internal-transfer drafts discarded",
  "已写入 {{n}} 笔聚合交易": "Wrote {{n}} aggregated transactions",

  // 邮件（提醒与同步）
  "邮件": "Mail",
  "邮件提醒与同步": "Mail reminders & sync",
  "通过邮件回复记账、每天定时提醒记账；解析出的记录只会先进入「聚合录入」的本地缓冲，确认入库后才会写入账本，不会自动记账。":
    "Record entries by replying to email and get a daily reminder to log them; parsed records only go into the Aggregate Entry local buffer and reach the ledger only after you confirm — nothing is booked automatically.",
  "邮箱连接": "Mailbox connection",
  "邮箱地址": "Email address",
  "用于发件与接收回复，也是默认的登录用户名":
    "Used as the sender and reply recipient, and as the default login name",
  "登录用户名": "Login username",
  "留空则使用邮箱地址": "Leave empty to use the email address",
  "默认同邮箱地址": "Defaults to the email address",
  "密码 / 授权码": "Password / app password",
  "已保存；留空表示不修改": "Saved; leave empty to keep it",
  "尚未保存密码": "No password saved yet",
  "已保存，留空不修改": "Saved — leave empty to keep",
  "请输入授权码": "Enter app password",
  "请使用邮箱设置里的「客户端授权码 / 应用专用密码」（QQ、163、Gmail 等），不要填写网页登录密码。":
    "Use the “client authorization code / app-specific password” from your mail provider settings (QQ, 163, Gmail, etc.) — not your web login password.",
  "服务商预设": "Provider preset",
  "选择后自动填入 SMTP / IMAP 配置；输入邮箱地址也会尝试自动识别（仅补充空字段，不覆盖已填写的内容）":
    "Fills in the SMTP / IMAP settings automatically; the email address is also auto-detected (only empty fields are filled, existing values are kept)",
  "163 邮箱": "163 Mail",
  "QQ 邮箱": "QQ Mail",
  "Gmail": "Gmail",
  "自定义": "Custom",
  "SMTP 服务器": "SMTP server",
  "IMAP 服务器": "IMAP server",
  "端口": "Port",
  "安全方式": "Security",
  "不加密": "None (plain)",
  "SSL/TLS": "SSL/TLS",
  "STARTTLS": "STARTTLS",
  "允许的发件人": "Allowed senders",
  "多个地址用逗号分隔；留空则只接受邮箱自身地址。只有白名单发件人的邮件会被处理。":
    "Comma-separated addresses; leave empty to accept only the mailbox itself. Only mail from these senders is processed.",
  "如：me@example.com, other@example.com": "e.g. me@example.com, other@example.com",
  "主题验证 token（可选）": "Subject verification token (optional)",
  "只允许字母、数字、_ 和 -（最多 64 个字符，区分大小写）；设置后主题前缀必须为 [BF1:token]，提醒邮件会自动带上；留空则主题以 [BF1] 开头即可（不校验 token）。":
    "Only letters, digits, _ and - are allowed (up to 64 characters, case-sensitive). When set, the subject prefix must be [BF1:token] and reminder emails include it automatically; leave empty to accept [BF1] alone (no token check).",
  "保存设置": "Save settings",
  "发送中…": "Sending…",
  "发送测试邮件": "Send test email",
  "测试邮件使用已保存的设置；直接回复它即可记账。":
    "The test email uses the saved settings; reply to it to record an entry.",
  "请填写邮箱地址": "Enter an email address",
  "邮箱地址格式不正确": "Invalid email address",
  "请填写 SMTP 服务器": "Enter the SMTP server",
  "请填写 IMAP 服务器": "Enter the IMAP server",
  "SMTP 端口必须是 1–65535 的整数": "SMTP port must be an integer between 1 and 65535",
  "IMAP 端口必须是 1–65535 的整数": "IMAP port must be an integer between 1 and 65535",
  "验证 token 只能包含字母、数字、_ 和 -，最多 64 个字符":
    "The verification token may only contain letters, digits, _ and - (up to 64 characters)",
  "请填写邮箱密码/授权码": "Enter the mailbox password / app password",
  "提醒时间格式应为 HH:MM": "Reminder time must be HH:MM",
  "邮件设置已保存": "Mail settings saved",
  "请先保存邮箱设置，再发送测试邮件": "Save the mail settings first, then send a test email",
  "测试邮件已发送到你的邮箱，可直接回复它记账":
    "Test email sent to your mailbox — reply to it to record an entry",
  "提醒设置": "Reminder settings",
  "启用每日邮件提醒": "Enable daily email reminder",
  "提醒时间": "Reminder time",
  "默认 21:00；每天最多一封": "Defaults to 21:00; at most one per day",
  "默认账户": "Default account",
  "留空 = 第一个可用账户": "Empty = first available account",
  "第一个可用账户（默认）": "First available account (default)",
  "默认预算池": "Default pool",
  "默认临时 tag": "Default temporary tag",
  "提醒邮件与未写 tag 的邮件记录使用": "Used by reminder emails and mail records without a tag",
  "未分类": "Uncategorized",
  "补发昨天错过的提醒": "Catch up yesterday's missed reminder",
  "应用或后台未在提醒时间运行时，下次启动会补发昨天；不补发更早的，启用当天也不补发昨天。":
    "If the app or background task wasn't running at the reminder time, yesterday's reminder is sent on the next launch; earlier days and the enable day itself are not caught up.",
  "只统计真实录入（手动记账或邮件审批入账）；通行证自动计提与月结不算记录。":
    "Only real entries count (manual or approved from mail); pass auto-accruals and month closes do not.",
  "已结账月份不提醒；每天最多一封提醒。": "Closed months are never reminded; at most one reminder per day.",
  "启用后，如果今天已过提醒时间且今天还没有记录，可能会立即发送今天的提醒。":
    "After enabling, if today's reminder time has passed and there is no entry today, today's reminder may be sent immediately.",
  "提醒邮件的主题本身就是可回复的记账模板，直接回复即可。":
    "The reminder subject is itself a reply-ready template — just reply to it.",
  "修改提醒设置后需点「保存设置」生效（与邮箱连接一起保存）。":
    "After changing reminder settings, click “Save settings” to apply them (saved together with the mailbox connection).",
  "还没有可用账户：启用提醒前请先到「账户」页创建账户。":
    "No available account yet: create one on the Accounts page before enabling reminders.",
  "后台提醒": "Background reminders",
  "已启用": "Enabled",
  "未启用": "Disabled",
  "最近后台检查": "Last background check",
  "提醒起始日": "Reminders since",
  "启用每日提醒的日期；早于该日不提醒、不补发":
    "The day the daily reminder was enabled; earlier days are neither reminded nor caught up",
  "处理中…": "Working…",
  "启用后台提醒": "Enable background reminders",
  "关闭后台提醒": "Disable background reminders",
  "已启用后台提醒": "Background reminders enabled",
  "已关闭后台提醒": "Background reminders disabled",
  "后台开关立即生效，无需点「保存设置」。":
    "The background toggle takes effect immediately — no need to click “Save settings”.",
  "会注册 Windows 计划任务 boxfuture-mail，每 5 分钟检查一次；关闭应用后仍可发送提醒。":
    "Registers the Windows scheduled task boxfuture-mail, which checks every 5 minutes; it can still send reminders after the app closes.",
  "首次启用或权限不足时可能弹出管理员 (UAC) 确认；取消则保持原状态。":
    "The first enable, or insufficient privileges, may prompt for administrator (UAC) approval; cancelling keeps the previous state.",
  "是否发送提醒由「启用每日邮件提醒」控制；未启用后台提醒时，只有应用运行时才会检查提醒。":
    "Whether a reminder is sent is controlled by “Enable daily email reminder”; without background reminders, it is only checked while the app is running.",
  "任务会指向当前程序与数据目录，移动程序后需重新开启或更新。":
    "The task points at the current executable and data directory, so re-enable or update it after moving the app.",
  "请先保存邮箱设置，后台任务才能实际发送提醒。":
    "Save the mail settings first so the background task can actually send reminders.",
  "同步与状态": "Sync & status",
  "已配置": "Configured",
  "未配置": "Not configured",
  "后台提醒已启用": "Background reminders on",
  "后台提醒未启用": "Background reminders off",
  "待拉入 {{n}} 笔": "{{n}} pending",
  "尚未保存邮箱设置：先保存左侧连接信息，保存后即可同步邮件与接收提醒。":
    "Mailbox not saved yet: save the connection settings on the left to sync mail and receive reminders.",
  "上次同步": "Last sync",
  "上次后台检查": "Last background check",
  "同步邮件并拉入 DWIM": "Sync mail into Aggregate Entry",
  "去聚合录入": "Go to Aggregate Entry",
  "保存邮箱设置后即可同步。": "Save the mail settings to enable syncing.",
  "同步只把邮件里的待定记录加入「聚合录入」的本地缓冲，不会写账本；还要在聚合录入里点「确认入库」才会写入。":
    "Syncing only adds pending mail records to the Aggregate Entry local buffer — nothing is written to the ledger until you click “Confirm & write” there.",
  "扫描 {{s}} 封 · 匹配 {{m}} 封": "Scanned {{s}} · matched {{m}}",
  "新增 {{n}} 笔待定记录": "{{n}} new pending records",
  "缓冲现有 {{n}} 笔": "{{n}} in buffer",
  "以下邮件处理失败或部分失败：": "These messages failed or partially failed:",
  "新增记录已进入聚合录入缓冲；请点「去聚合录入」检查并确认入库。":
    "New records are in the Aggregate Entry buffer; click “Go to Aggregate Entry” to review and confirm them.",
  "最近提醒": "Recent reminders",
  "暂无提醒记录": "No reminders yet",
  "启用每日提醒后，到点发送的提醒会显示在这里":
    "Reminders sent after enabling the daily reminder appear here",
  "已尝试 {{n}} 次": "{{n}} attempt(s)",
  "最近邮件": "Recent mail",
  "暂无邮件记录": "No mail yet",
  "同步或回复提醒邮件后会显示在这里": "Synced mail and replies to reminders appear here",
  "{{n}} 条记录": "{{n}} record(s)",
  "来自 {{a}}": "From {{a}}",
  "协议速查": "Protocol cheat sheet",
  "在邮件主题、正文或 json / csv 附件里写下记录即可；只处理白名单发件人的邮件。提醒邮件的主题本身就是可回复的模板：直接回复即可记账，改主题里的 date / account / pool / tag 即可调整归属。完整规则见 README 与 docs/email-api.md。":
    "Write records in the subject, body, or a json / csv attachment; only mail from allowed senders is processed. The reminder subject is a reply-ready template: just reply to record an entry, and edit date / account / pool / tag in the subject to change attribution. See README and docs/email-api.md for the full rules.",
  "主题（date / account / pool / tag 等字段）": "Subject (date / account / pool / tag fields)",
  "设置了 token 后主题必须带 [BF1:<token>]：": "When a token is set, the subject must include [BF1:<token>]:",
  "主题也可以只带金额，例如：": "The subject can carry just an amount, e.g.:",
  "正文（每行一笔：金额 项目，可用 | 追加备注）":
    "Body (one entry per line: amount item, with an optional | note)",
  "CSV 附件": "CSV attachment",
  "JSON 附件": "JSON attachment",
  "回复邮件时带 Re: 前缀也能识别；回复提醒时请把内容写在最上方（原邮件引用 / ---- 分隔线之前，之后的内容不会被解析）。":
    "Replies with a Re: prefix are recognised too; when replying to a reminder, write at the very top (above the quoted original / the ---- separator; anything after it is not parsed).",
  "日期缺省时使用邮件的发送日期（本地时区）；同一天多封邮件逐封处理，进入缓冲后按发送时间排序。":
    "A missing date defaults to the email's sent date (local time); multiple emails on the same day are handled individually and buffered records are sorted by send time.",
  "正文行只识别金额、项目、备注；日期、账户、池、tag 取自主题。":
    "Body lines only carry amount, item and note; date, account, pool and tag come from the subject.",
  "主题里的字段作为默认值；CSV / JSON 行可用 kind、date、account、tag 等字段覆盖对应字段。":
    "Subject fields act as defaults; CSV / JSON rows can override individual fields such as kind, date, account and tag.",
  "仅读取 json / csv 附件，其他附件会被忽略；期货订单仅支持 JSON（含 lines）。":
    "Only json / csv attachments are read; other attachments are ignored. Futures orders are supported only as JSON (with lines).",
  "首次同步只扫描最近 7 天的 INBOX，之后按 UID 增量；已读邮件也会处理，只读不会标已读或删除。":
    "The first sync scans only the last 7 days of INBOX, then processes new UIDs incrementally; read mail is processed too and the mailbox is never marked read, moved or deleted.",
  "解析出的记录只进入聚合录入缓冲，仍需「确认入库」才写账本。":
    "Parsed records only enter the Aggregate Entry buffer and still need “Confirm & write” to reach the ledger.",
  "完整字段表与限制见 README 与 docs/email-api.md。":
    "See README and docs/email-api.md for the full field table and limits.",
  "读取邮件设置失败": "Failed to load mail settings",
  "今天": "Today",
  "补发": "Catch-up",
  "发送中": "Sending",
  "已发送": "Sent",
  "成功": "Success",
  "失败": "Failed",
  "部分失败": "Partially failed",
  "（无主题）": "(no subject)",
  "复制": "Copy",
  "已复制": "Copied",
  "复制失败，请手动选择文本复制": "Copy failed — please select the text and copy it manually",
  "已从邮件拉入 {{n}} 笔记录（尚未写入账本）": "Pulled {{n}} records from mail (not written to the ledger yet)",
  "没有新的邮件记录": "No new mail records",
  "记录已拉入缓冲，但标记邮件已导入失败：{{e}}":
    "Records were added to the buffer, but marking the mail as imported failed: {{e}}",
  "邮件同步拉入的待定记录也会进入这个缓冲；同样只有点「确认入库」才会写入账本，不会自动记账。":
    "Pending records pulled from mail also land in this buffer; nothing is written to the ledger until you click “Confirm & write”.",
  "同步中…": "Syncing…",
  "同步邮件": "Sync mail",
  "部分邮件未能处理": "Some mail could not be processed",
  "已从邮件拉入 {{n}} 笔记录（尚未写入账本）；另有 {{m}} 封邮件处理失败或部分失败：":
    "Pulled {{n}} records from mail (not written to the ledger yet); {{m}} message(s) failed or partially failed:",
  "有 {{m}} 封邮件处理失败或部分失败：": "{{m}} message(s) failed or partially failed:",
  "已解析出的记录会保留在缓冲中；失败邮件请根据错误信息修正后重新发送。":
    "Records that could be parsed stay in the buffer; fix the failed mail based on the error and send it again.",
  "写入本地缓冲失败：{{e}}": "Failed to write the local buffer: {{e}}",
  "写入邮件拉入记录失败：{{e}}": "Failed to record the mail-import tombstones: {{e}}",
};

function detectLang(): Lang {
  try {
    const saved = localStorage.getItem(STORAGE_KEY);
    if (saved === "zh" || saved === "en") return saved;
  } catch {
    // localStorage 不可用时忽略
  }
  const nav =
    (typeof navigator !== "undefined" && (navigator.language || navigator.languages?.[0])) || "zh";
  return nav.toLowerCase().startsWith("zh") ? "zh" : "en";
}

function translate(lang: Lang, zh: string, vars?: Record<string, string | number>): string {
  let out = zh;
  if (lang === "en") {
    const hit = EN[zh];
    if (hit) out = hit;
  }
  if (vars) {
    for (const [k, v] of Object.entries(vars)) {
      out = out.split(`{{${k}}}`).join(String(v));
    }
  }
  return out;
}

interface I18nCtx {
  lang: Lang;
  setLang: (l: Lang) => void;
  t: (zh: string, vars?: Record<string, string | number>) => string;
}

const Ctx = createContext<I18nCtx>({
  lang: "zh",
  setLang: () => {},
  t: (s) => s,
});

let currentLang: Lang = detectLang();

export function I18nProvider({ children }: { children: ReactNode }) {
  const [lang, setLangState] = useState<Lang>(() => detectLang());
  // 同步到模块级，供组件外的 t() 使用
  currentLang = lang;

  useEffect(() => {
    try {
      localStorage.setItem(STORAGE_KEY, lang);
    } catch {
      // 忽略
    }
    document.documentElement.lang = lang === "zh" ? "zh-CN" : "en";
  }, [lang]);

  const value = useMemo<I18nCtx>(
    () => ({
      lang,
      setLang: setLangState,
      t: (zh, vars) => translate(lang, zh, vars),
    }),
    [lang],
  );

  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}

export function useT() {
  return useContext(Ctx);
}

/** 组件外也能用的翻译函数（当前语言由 I18nProvider 同步） */
export function t(zh: string, vars?: Record<string, string | number>): string {
  return translate(currentLang, zh, vars);
}

/** 当前语言，供日期/月份等格式化使用 */
export function getLang(): Lang {
  return currentLang;
}
