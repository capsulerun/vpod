use std::path::PathBuf;

use crate::clint::{CLINT_BASE, CLINT_SIZE, Clint, TIMER_FREQUENCY};
use crate::cow_ram::CowRam;
use crate::dtb;
use crate::plic::{PLIC_BASE, PLIC_SIZE, Plic};
use crate::trace::{SyscallTracer, TraceOptions, Tracer};
use crate::uart::Uart;
use crate::virtio::RamView;
use crate::virtio::blk::VirtioBlk;
use crate::virtio::console::VirtioConsole;
use crate::virtio::fs::{Mount, VirtioFs};
use crate::virtio::net::VirtioNet;
use crate::virtio::network_policy::NetworkPolicy;
use crate::virtio::secrets::SecretBinding;
use crate::virtio::slirp::SlirpBackend;

use crate::{
    GUEST_MAC, KERNEL_OFFSET, LOW_RAM_BASE, LOW_RAM_SIZE, RAM_BASE, UART_BASE, UART_CTRL_BASE,
    UART_CTRL_IRQ, UART_CTRL_SIZE, UART_DATA_BASE, UART_DATA_IRQ, UART_DATA_SIZE, UART_IRQ,
    UART_SIZE, UART_STDERR_BASE, UART_STDERR_IRQ, UART_STDERR_SIZE, VIRTIO_BASE, VIRTIO_BLK_IRQ,
    VIRTIO_CONSOLE_IRQ, VIRTIO_FS_BASE_IRQ, VIRTIO_MAX_FS, VIRTIO_NET_IRQ, VIRTIO_SIZE,
};

use riscv_core::csr::{MIP_MEIP, MIP_MSIP, MIP_MTIP, MIP_SEIP};
use riscv_core::{Hart, SystemBus};

pub struct MachineBus {
    pub ram: CowRam,
    ram_mask: u64,
    pub low_ram: Vec<u8>,
    pub uart: Uart,
    pub uart_stderr: Uart,
    pub uart_ctrl: Uart,
    pub uart_data: Uart,
    pub clint: Clint,
    pub plic: Plic,
    pub blk: Option<VirtioBlk>,
    pub console: VirtioConsole,
    pub net: Option<VirtioNet<SlirpBackend>>,
    pub fs_devices: Vec<VirtioFs>,
    tracer: Option<Tracer>,
    syscall_tracer: Option<Box<SyscallTracer>>,
}

impl MachineBus {
    pub fn new(ram_size: u64, ram: CowRam) -> Self {
        assert!(
            ram_size.is_power_of_two(),
            "ram_size must be a power of two"
        );

        Self {
            ram,
            ram_mask: ram_size - 1,
            low_ram: vec![0u8; LOW_RAM_SIZE as usize],
            uart: Uart::new(),
            uart_stderr: Uart::new(),
            uart_ctrl: Uart::new(),
            uart_data: Uart::new(),
            clint: Clint::new(),
            plic: Plic::new(),
            blk: None,
            console: VirtioConsole::new(),
            net: None,
            fs_devices: Vec::new(),
            tracer: None,
            syscall_tracer: None,
        }
    }

    pub fn attach_blk(&mut self, file: std::fs::File) -> std::io::Result<()> {
        self.blk = Some(VirtioBlk::new(file)?);
        Ok(())
    }

    pub fn attach_net(&mut self) {
        self.attach_net_with(Vec::new(), NetworkPolicy::unrestricted());
    }

    pub fn attach_net_with(&mut self, secrets: Vec<SecretBinding>, policy: NetworkPolicy) {
        let backend = SlirpBackend::configured(GUEST_MAC, secrets, policy);
        self.net = Some(VirtioNet::new(backend, GUEST_MAC));
    }

    pub fn attach_fs(&mut self, mounts: Vec<Mount>) {
        self.fs_devices = (0..crate::VIRTIO_MAX_FS)
            .map(|i| {
                let tag = format!("vfs{}", i);
                if let Some(mount) = mounts.get(i).cloned() {
                    VirtioFs::new_single(mount, &tag)
                } else {
                    VirtioFs::new_single(
                        Mount {
                            host_path: PathBuf::new(),
                            tag: tag.clone(),
                            writable: false,
                        },
                        &tag,
                    )
                }
            })
            .collect();
    }

    pub fn start_trace(&mut self, options: TraceOptions) {
        let tracer = Tracer::new(options);
        tracer.set_guest_ns(self.guest_ns());
        self.attach_tracer(Some(tracer));
    }

    pub fn stop_trace(&mut self) {
        self.attach_tracer(None);
    }

    pub fn traces_syscalls(&self) -> bool {
        self.syscall_tracer.is_some()
    }

    pub fn set_trace_quiet(&mut self, quiet: bool) {
        if let Some(syscall_tracer) = &mut self.syscall_tracer {
            syscall_tracer.set_quiet(quiet);
        }
    }

    pub fn seed_trace_working_directory(&mut self, process_id: u32, path: String) {
        if let Some(syscall_tracer) = &mut self.syscall_tracer {
            syscall_tracer.seed_working_directory(process_id, path);
        }
    }

    pub fn tracer(&self) -> Option<&Tracer> {
        self.tracer.as_ref()
    }

    fn attach_tracer(&mut self, tracer: Option<Tracer>) {
        if let Some(network_device) = &mut self.net {
            network_device.backend_mut().set_tracer(tracer.clone());
        }

        for fs_device in &mut self.fs_devices {
            fs_device.set_tracer(tracer.clone());
        }

        self.syscall_tracer = tracer
            .clone()
            .filter(|tracer| {
                tracer.traces_processes() || tracer.traces_files() || tracer.traces_network()
            })
            .map(|tracer| Box::new(SyscallTracer::new(tracer)));
        self.tracer = tracer;
    }

    fn guest_ns(&self) -> u64 {
        self.clint.mtime() * (1_000_000_000 / TIMER_FREQUENCY)
    }

    fn sync_trace_clock(&self) {
        if let Some(tracer) = &self.tracer {
            tracer.set_guest_ns(self.guest_ns());
        }
    }

    pub fn ram_size(&self) -> u64 {
        self.ram.len() as u64
    }

    pub fn dirty_pages(&self) -> Vec<u32> {
        self.ram.dirty_pages()
    }

    pub fn load_ram(&mut self, offset: u64, data: &[u8]) {
        self.ram.write_from(offset as usize, data);
    }

    pub fn load_low_ram(&mut self, offset: u64, data: &[u8]) {
        let start = offset as usize;
        self.low_ram[start..start + data.len()].copy_from_slice(data);
    }

    pub fn poll(&mut self, hart: &mut Hart) {
        hart.csr.time = self.clint.mtime();

        let (timer_interrupt_pending, software_interrupt_pending) =
            self.clint.get_interrupt_status();

        if timer_interrupt_pending {
            hart.csr.mip |= MIP_MTIP;
        } else {
            hart.csr.mip &= !MIP_MTIP;
        }

        if software_interrupt_pending {
            hart.csr.mip |= MIP_MSIP;
        } else {
            hart.csr.mip &= !MIP_MSIP;
        }

        self.sync_trace_clock();

        if let Some(network_device) = &mut self.net {
            let mask = self.ram_mask;
            let mut ram = RamView::new(&mut self.ram, mask);

            network_device.poll_rx(&mut ram);
        }

        if self.refresh_external_interrupt() {
            hart.csr.mip |= MIP_MEIP | MIP_SEIP;
        } else {
            hart.csr.mip &= !(MIP_MEIP | MIP_SEIP);
        }
    }

    pub fn refresh_external_interrupt(&mut self) -> bool {
        self.plic.set_irq(UART_IRQ, self.uart.irq_pending.get());
        self.plic
            .set_irq(UART_STDERR_IRQ, self.uart_stderr.irq_pending.get());
        self.plic
            .set_irq(UART_CTRL_IRQ, self.uart_ctrl.irq_pending.get());
        self.plic
            .set_irq(UART_DATA_IRQ, self.uart_data.irq_pending.get());

        if let Some(block_device) = &self.blk {
            self.plic
                .set_irq(VIRTIO_BLK_IRQ, block_device.mmio.int_status != 0);
        }

        self.plic
            .set_irq(VIRTIO_CONSOLE_IRQ, self.console.mmio.int_status != 0);

        if let Some(network_device) = &self.net {
            self.plic
                .set_irq(VIRTIO_NET_IRQ, network_device.mmio.int_status != 0);
        }

        for (i, fs_device) in self.fs_devices.iter().enumerate() {
            self.plic.set_irq(
                VIRTIO_FS_BASE_IRQ + i as u32,
                fs_device.mmio.int_status != 0,
            );
        }

        self.plic.irq_pending()
    }

    pub fn net_rx_pending(&self) -> bool {
        self.net.as_ref().is_some_and(|n| n.rx_pending())
    }

    pub fn net_has_active_connections(&self) -> bool {
        self.net
            .as_ref()
            .is_some_and(|n| n.has_active_connections())
    }

    pub fn has_pending_io(&self) -> bool {
        self.uart.rx_pending()
            || self.uart_data.rx_pending()
            || self.net_rx_pending()
            || self.fs_reply_pending()
    }

    pub fn fs_reply_pending(&self) -> bool {
        self.fs_devices
            .iter()
            .any(|fs_device| fs_device.mmio.int_status != 0)
    }

    pub fn drain_console_tx(&mut self) -> Vec<u8> {
        let bytes = self.console.tx_buf.clone();
        self.console.tx_buf.clear();

        bytes
    }

    pub fn flush_console_to_stdout(&mut self) {
        self.console.flush_tx_to_stdout();
    }

    pub fn flush_console_rx(&mut self) {
        let mask = self.ram_mask;
        let mut ram = RamView::new(&mut self.ram, mask);

        self.console.flush_rx(&mut ram);
    }

    #[inline(always)]
    fn ram_index(&self, physical_address: u64) -> usize {
        (physical_address - RAM_BASE) as usize & self.ram_mask as usize
    }

    #[inline(always)]
    fn ram_write_u8(&mut self, physical_address: u64, value: u8) {
        let index = self.ram_index(physical_address);
        self.ram.write_u8(index, value);
    }

    #[inline(always)]
    fn ram_read_u8(&self, physical_address: u64) -> u8 {
        let index = self.ram_index(physical_address);
        self.ram.read_u8(index)
    }

    fn virtio_device_slot(&self, address: u64) -> Option<usize> {
        let num_slots = 3 + VIRTIO_MAX_FS;

        if (VIRTIO_BASE..VIRTIO_BASE + VIRTIO_SIZE * num_slots as u64).contains(&address) {
            Some(((address - VIRTIO_BASE) / VIRTIO_SIZE) as usize)
        } else {
            None
        }
    }

    fn virtio_register_offset(address: u64) -> u64 {
        (address - VIRTIO_BASE) % VIRTIO_SIZE
    }
}

impl SystemBus for MachineBus {
    #[inline]
    fn read_byte(&mut self, address: u64) -> u8 {
        if address >= RAM_BASE && address < RAM_BASE + self.ram_mask + 1 {
            return self.ram_read_u8(address);
        }

        if address < LOW_RAM_BASE + LOW_RAM_SIZE {
            return self.low_ram[(address - LOW_RAM_BASE) as usize];
        }

        if (UART_BASE..UART_BASE + UART_SIZE).contains(&address) {
            return self.uart.read_register((address - UART_BASE) as u8);
        }

        if (UART_STDERR_BASE..UART_STDERR_BASE + UART_STDERR_SIZE).contains(&address) {
            return self
                .uart_stderr
                .read_register((address - UART_STDERR_BASE) as u8);
        }

        if (UART_CTRL_BASE..UART_CTRL_BASE + UART_CTRL_SIZE).contains(&address) {
            return self
                .uart_ctrl
                .read_register((address - UART_CTRL_BASE) as u8);
        }

        if (UART_DATA_BASE..UART_DATA_BASE + UART_DATA_SIZE).contains(&address) {
            return self
                .uart_data
                .read_register((address - UART_DATA_BASE) as u8);
        }

        if let Some(slot) = self.virtio_device_slot(address) {
            let offset = Self::virtio_register_offset(address);
            let word_offset = offset & !3;
            let byte_index = (offset & 3) as usize;
            let word = match slot {
                0 => self.blk.as_ref().map_or(0, |b| b.mmio.read(word_offset)),
                1 => self.console.mmio.read(word_offset),
                2 => self.net.as_ref().map_or(0, |n| n.mmio.read(word_offset)),
                s if s >= 3 => self
                    .fs_devices
                    .get(s - 3)
                    .map_or(0, |f| f.mmio.read(word_offset)),
                _ => 0,
            };

            return (word >> (byte_index * 8)) as u8;
        }

        0
    }

    #[inline(always)]
    fn read_halfword(&mut self, address: u64) -> u16 {
        if address >= RAM_BASE && address + 1 < RAM_BASE + self.ram.len() as u64 {
            let index = (address - RAM_BASE) as usize;

            return self.ram.read_u16(index);
        }

        u16::from_le_bytes([self.read_byte(address), self.read_byte(address + 1)])
    }

    #[inline(always)]
    fn read_word(&mut self, address: u64) -> u32 {
        if address >= RAM_BASE && address + 3 < RAM_BASE + self.ram.len() as u64 {
            let index = (address - RAM_BASE) as usize;

            return self.ram.read_u32(index);
        }

        if (CLINT_BASE..CLINT_BASE + CLINT_SIZE - 3).contains(&address) {
            return self.clint.read_register(address - CLINT_BASE);
        }

        if (PLIC_BASE..PLIC_BASE + PLIC_SIZE - 3).contains(&address) {
            self.refresh_external_interrupt();

            return self.plic.read_register(address - PLIC_BASE);
        }

        if let Some(slot) = self.virtio_device_slot(address) {
            let offset = Self::virtio_register_offset(address);
            return match slot {
                0 => self
                    .blk
                    .as_ref()
                    .map_or(0, |device| device.mmio.read(offset)),
                1 => self.console.mmio.read(offset),
                2 => self
                    .net
                    .as_ref()
                    .map_or(0, |device| device.mmio.read(offset)),
                s if s >= 3 => self
                    .fs_devices
                    .get(s - 3)
                    .map_or(0, |d| d.mmio.read(offset)),
                _ => 0,
            };
        }

        u32::from_le_bytes([
            self.read_byte(address),
            self.read_byte(address + 1),
            self.read_byte(address + 2),
            self.read_byte(address + 3),
        ])
    }

    #[inline(always)]
    fn read_doubleword(&mut self, address: u64) -> u64 {
        if address >= RAM_BASE && address + 7 < RAM_BASE + self.ram.len() as u64 {
            let index = (address - RAM_BASE) as usize;

            return self.ram.read_u64(index);
        }

        (self.read_word(address) as u64) | ((self.read_word(address + 4) as u64) << 32)
    }

    #[inline]
    fn write_byte(&mut self, address: u64, value: u8) {
        if address >= RAM_BASE && address < RAM_BASE + self.ram_mask + 1 {
            self.ram_write_u8(address, value);
            return;
        }

        if address < LOW_RAM_BASE + LOW_RAM_SIZE {
            self.low_ram[(address - LOW_RAM_BASE) as usize] = value;
            return;
        }

        if (UART_BASE..UART_BASE + UART_SIZE).contains(&address) {
            self.uart.write_register((address - UART_BASE) as u8, value);
            return;
        }

        if (UART_STDERR_BASE..UART_STDERR_BASE + UART_STDERR_SIZE).contains(&address) {
            self.uart_stderr
                .write_register((address - UART_STDERR_BASE) as u8, value);

            return;
        }

        if (UART_CTRL_BASE..UART_CTRL_BASE + UART_CTRL_SIZE).contains(&address) {
            self.uart_ctrl
                .write_register((address - UART_CTRL_BASE) as u8, value);

            return;
        }

        if (UART_DATA_BASE..UART_DATA_BASE + UART_DATA_SIZE).contains(&address) {
            self.uart_data
                .write_register((address - UART_DATA_BASE) as u8, value);
        }
    }

    #[inline]
    fn write_halfword(&mut self, address: u64, value: u16) {
        let [low_byte, high_byte] = value.to_le_bytes();
        self.write_byte(address, low_byte);
        self.write_byte(address + 1, high_byte);
    }

    #[inline(always)]
    fn write_word(&mut self, address: u64, value: u32) {
        let [byte_0, byte_1, byte_2, byte_3] = value.to_le_bytes();

        if address >= RAM_BASE && address + 3 < RAM_BASE + self.ram.len() as u64 {
            let index = (address - RAM_BASE) as usize;

            self.ram.write_u32(index, value);
            return;
        }

        if (CLINT_BASE..CLINT_BASE + CLINT_SIZE - 3).contains(&address) {
            self.clint.write_register(address - CLINT_BASE, value);
            return;
        }

        if (PLIC_BASE..PLIC_BASE + PLIC_SIZE - 3).contains(&address) {
            self.plic.write_register(address - PLIC_BASE, value);
            return;
        }

        if let Some(slot) = self.virtio_device_slot(address) {
            let offset = Self::virtio_register_offset(address);
            let notify_queue_index = match slot {
                0 => self
                    .blk
                    .as_mut()
                    .and_then(|device| device.mmio.write(offset, value)),
                1 => self.console.mmio.write(offset, value),
                2 => self
                    .net
                    .as_mut()
                    .and_then(|device| device.mmio.write(offset, value)),
                s if s >= 3 => self
                    .fs_devices
                    .get_mut(s - 3)
                    .and_then(|d| d.mmio.write(offset, value)),
                _ => None,
            };

            if let Some(queue_index) = notify_queue_index {
                self.sync_trace_clock();

                let mask = self.ram_mask;
                let mut ram = RamView::new(&mut self.ram, mask);

                match slot {
                    0 => {
                        if let Some(block_device) = &mut self.blk {
                            block_device.notify(&mut ram);
                        }
                    }
                    1 => self.console.notify(queue_index, &mut ram),
                    2 => {
                        if let Some(network_device) = &mut self.net {
                            network_device.notify(queue_index, &mut ram);
                        }
                    }
                    s if s >= 3 => {
                        if let Some(fs_device) = self.fs_devices.get_mut(s - 3) {
                            fs_device.notify(queue_index, &mut ram);
                        }
                    }
                    _ => {}
                }
            }

            return;
        }

        self.write_byte(address, byte_0);
        self.write_byte(address + 1, byte_1);
        self.write_byte(address + 2, byte_2);
        self.write_byte(address + 3, byte_3);
    }

    #[inline(always)]
    fn write_doubleword(&mut self, address: u64, value: u64) {
        if address >= RAM_BASE && address + 7 < RAM_BASE + self.ram.len() as u64 {
            let index = (address - RAM_BASE) as usize;
            self.ram.write_u64(index, value);
            return;
        }

        self.write_word(address, value as u32);
        self.write_word(address + 4, (value >> 32) as u32);
    }

    fn ram_load_page(&mut self, address: u64) -> Option<*const u8> {
        let page_base = address & !0xfff;
        if page_base < RAM_BASE {
            return None;
        }

        let page = ((page_base - RAM_BASE) as usize) >> 12;
        if page >= self.ram.num_pages() {
            return None;
        }

        Some(self.ram.page_ptr(page))
    }

    fn ram_store_page(&mut self, address: u64) -> Option<*mut u8> {
        let page_base = address & !0xfff;
        if page_base < RAM_BASE {
            return None;
        }

        let page = ((page_base - RAM_BASE) as usize) >> 12;
        if page >= self.ram.num_pages() {
            return None;
        }

        Some(self.ram.page_mut_ptr(page))
    }

    fn drain_device_written_pages(&mut self, visit: &mut dyn FnMut(u64)) -> bool {
        let first_ram_page = RAM_BASE >> 12;
        self.ram
            .drain_device_written_pages(|page| visit(first_ram_page + page as u64));
        true
    }

    #[inline(always)]
    fn ram_epoch(&self) -> u64 {
        self.ram.epoch()
    }

    #[inline(always)]
    fn timer_interrupt_pending(&self) -> Option<bool> {
        Some(self.clint.get_interrupt_status().0)
    }

    fn external_interrupt_pending(&mut self) -> Option<bool> {
        Some(self.refresh_external_interrupt())
    }

    #[inline]
    fn syscall_trace_enabled(&self) -> bool {
        self.syscall_tracer.is_some()
    }

    fn on_syscall_entry(&mut self, entry: riscv_core::SyscallEntry, satp: u64) {
        if let Some(mut syscall_tracer) = self.syscall_tracer.take() {
            syscall_tracer.on_entry(entry, self, satp);
            self.syscall_tracer = Some(syscall_tracer);
        }
    }

    fn on_syscall_return(&mut self, task: u64, return_pc: u64, value: i64, satp: u64) {
        if let Some(mut syscall_tracer) = self.syscall_tracer.take() {
            syscall_tracer.on_return(task, return_pc, value, self, satp);
            self.syscall_tracer = Some(syscall_tracer);
        }
    }
}

fn kernel_entry_and_offset(kernel: &[u8]) -> (u64, u64) {
    if kernel.len() >= 64 && kernel[0..4] == *b"\x7fELF" {
        let entry_point = u64::from_le_bytes(kernel[24..32].try_into().unwrap());
        return (entry_point, entry_point.saturating_sub(RAM_BASE));
    }

    if kernel.len() >= 16 && kernel[0..2] == *b"MZ" {
        let text_offset = u64::from_le_bytes(kernel[8..16].try_into().unwrap());
        return (RAM_BASE + text_offset, text_offset);
    }

    (RAM_BASE + KERNEL_OFFSET, KERNEL_OFFSET)
}

pub fn boot(
    bus: &mut MachineBus,
    hart: &mut Hart,
    bios: Option<&[u8]>,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    bootargs: &str,
) {
    let ram_size = bus.ram_size();

    let (entry_point, kernel_load_offset) = if bios.is_some() {
        (RAM_BASE, KERNEL_OFFSET)
    } else {
        kernel_entry_and_offset(kernel)
    };

    if let Some(bios_data) = bios {
        bus.load_ram(0, bios_data);
    }

    bus.load_ram(kernel_load_offset, kernel);

    let kernel_end_aligned = kernel_load_offset + ((kernel.len() as u64 + 0xfff) & !0xfff);

    let (initrd_start, initrd_end) = if let Some(initrd_data) = initrd {
        let after_kernel_aligned = (kernel_end_aligned + 0xff_ffff) & !0xf_ffff;

        let start_offset = if bios.is_some() {
            after_kernel_aligned.max(0x4000000)
        } else {
            after_kernel_aligned
        };

        assert!(
            start_offset + initrd_data.len() as u64 <= ram_size,
            "initrd too large for RAM: need {} MB, have {} MB",
            (start_offset + initrd_data.len() as u64) / (1024 * 1024),
            ram_size / (1024 * 1024),
        );

        bus.load_ram(start_offset, initrd_data);
        let end_offset = start_offset + initrd_data.len() as u64;

        (RAM_BASE + start_offset, RAM_BASE + end_offset)
    } else {
        (0, 0)
    };

    let dtb_data = dtb::build(
        RAM_BASE,
        ram_size,
        UART_BASE,
        CLINT_BASE,
        PLIC_BASE,
        UART_IRQ,
        TIMER_FREQUENCY,
        VIRTIO_BASE,
        VIRTIO_SIZE,
        &[VIRTIO_BLK_IRQ, VIRTIO_CONSOLE_IRQ, VIRTIO_NET_IRQ],
        bus.blk.is_some(),
        bus.net.is_some(),
        VIRTIO_MAX_FS,
        bootargs,
        initrd_start,
        initrd_end,
        UART_STDERR_BASE,
        UART_STDERR_IRQ,
        UART_CTRL_BASE,
        UART_CTRL_IRQ,
        UART_DATA_BASE,
        UART_DATA_IRQ,
    );

    let dtb_offset = if bios.is_some() {
        0x2200000u64
    } else {
        (ram_size - dtb_data.len() as u64) & !0xfff
    };

    assert!(
        dtb_offset + dtb_data.len() as u64 <= ram_size,
        "DTB offset {:#x} out of range for {}MB RAM",
        dtb_offset,
        ram_size >> 20
    );

    let dtb_physical_address = RAM_BASE + dtb_offset;
    bus.load_ram(dtb_offset, &dtb_data);

    let _ = std::fs::write("/tmp/vpod.dtb", &dtb_data);

    let dtb_magic = bus.ram.read_u32(dtb_offset as usize);

    eprintln!(
        "[boot] entry={:#x} kernel={:#x}+{:#x} initrd={:#x}..{:#x} dtb={:#x} dtb_magic={:#010x}({}) dtb_size={}",
        entry_point,
        RAM_BASE + kernel_load_offset,
        kernel.len(),
        initrd_start,
        initrd_end,
        dtb_physical_address,
        dtb_magic.swap_bytes(),
        if dtb_magic.swap_bytes() == 0xd00dfeed {
            "OK"
        } else {
            "NOPE!"
        },
        dtb_data.len()
    );

    hart.regs.pc = entry_point;
    hart.regs.write(10, 0);
    hart.regs.write(11, dtb_physical_address);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plic::PLIC_CLAIM_COMPLETE_OFFSET;

    const IER_RX_READY: u8 = 1 << 0;
    const REGISTER_RBR: u8 = 0;
    const REGISTER_IER: u8 = 1;

    fn bus_with_one_console_byte() -> MachineBus {
        const RAM_SIZE: u64 = 1 << 20;

        let mut bus = MachineBus::new(RAM_SIZE, CowRam::new(RAM_SIZE));

        bus.uart.write_register(REGISTER_IER, IER_RX_READY);
        bus.uart.push_rx(b'x');
        bus.refresh_external_interrupt();

        bus
    }

    #[test]
    fn a_finished_mount_reply_keeps_the_machine_out_of_idle() {
        const RAM_SIZE: u64 = 1 << 20;

        let mut bus = MachineBus::new(RAM_SIZE, CowRam::new(RAM_SIZE));
        bus.attach_fs(vec![Mount {
            host_path: PathBuf::from("/"),
            tag: "vfs0".to_string(),
            writable: false,
        }]);

        assert!(
            !bus.has_pending_io(),
            "an idle mount already looks like pending work"
        );

        bus.fs_devices[0].mmio.int_status |= 1;

        assert!(
            bus.has_pending_io(),
            "a finished mount reply left the guest idle, so every request waits \
             for the next timer tick and mounts run several times slower"
        );
    }

    #[test]
    fn draining_the_console_drops_its_interrupt_line() {
        let mut bus = bus_with_one_console_byte();
        assert!(
            bus.refresh_external_interrupt(),
            "queued byte raised no line"
        );

        assert_eq!(bus.uart.read_register(REGISTER_RBR), b'x');

        assert!(
            !bus.refresh_external_interrupt(),
            "console line still asserted after the guest read the last byte"
        );
    }

    #[test]
    fn claim_does_not_replay_a_line_the_device_dropped() {
        let mut bus = bus_with_one_console_byte();
        assert_eq!(bus.uart.read_register(REGISTER_RBR), b'x');

        assert_eq!(
            bus.read_word(PLIC_BASE + PLIC_CLAIM_COMPLETE_OFFSET),
            0,
            "claim returned an interrupt recorded by an earlier poll"
        );
    }

    const JUMP_TO_SELF: u32 = 0x0000_006f;
    const FENCE_I: u32 = 0x0000_100f;
    const FENCE_I_PAGE: u64 = RAM_BASE + 0x1000;

    fn load_x5_with(value: u32) -> u32 {
        (value << 20) | (5 << 7) | 0x13
    }

    fn load_words(bus: &mut MachineBus, address: u64, words: &[u32]) {
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        bus.load_ram(address - RAM_BASE, &bytes);
    }

    fn run_from(hart: &mut Hart, bus: &mut MachineBus, pc: u64) {
        hart.regs.pc = pc;
        hart.run(bus, 16);
    }

    fn machine_with_code_decoded_at_ram_base() -> (Hart, MachineBus) {
        const RAM_SIZE: u64 = 1 << 20;

        let mut bus = MachineBus::new(RAM_SIZE, CowRam::new(RAM_SIZE));
        let mut hart = Hart::new(RAM_BASE);
        load_words(&mut bus, RAM_BASE, &[load_x5_with(1), JUMP_TO_SELF]);
        load_words(&mut bus, FENCE_I_PAGE, &[FENCE_I, JUMP_TO_SELF]);

        run_from(&mut hart, &mut bus, RAM_BASE);
        assert_eq!(hart.regs.read(5), 1);
        assert!(
            hart.blocks.lookup(RAM_BASE).is_some(),
            "nothing was decoded"
        );

        (hart, bus)
    }

    #[test]
    fn code_a_device_overwrote_is_decoded_again_after_fence_i() {
        let (mut hart, mut bus) = machine_with_code_decoded_at_ram_base();

        let mask = bus.ram_mask;
        RamView::new(&mut bus.ram, mask).write_u32(RAM_BASE, load_x5_with(2));
        run_from(&mut hart, &mut bus, FENCE_I_PAGE);
        run_from(&mut hart, &mut bus, RAM_BASE);

        assert_eq!(
            hart.regs.read(5),
            2,
            "a block decoded before a device overwrote its page survived FENCE.I, \
             so the guest ran code that is no longer in memory"
        );
    }

    #[test]
    fn fence_i_keeps_code_nothing_overwrote() {
        let (mut hart, mut bus) = machine_with_code_decoded_at_ram_base();

        run_from(&mut hart, &mut bus, FENCE_I_PAGE);

        assert!(
            hart.blocks.lookup(RAM_BASE).is_some(),
            "FENCE.I dropped code nothing had overwritten; a JIT fences thousands \
             of times per process and would re-decode its working set on each"
        );
    }

    #[test]
    fn claim_still_reports_a_line_that_is_asserted() {
        let mut bus = bus_with_one_console_byte();

        assert_eq!(
            bus.read_word(PLIC_BASE + PLIC_CLAIM_COMPLETE_OFFSET),
            UART_IRQ,
            "claim missed an interrupt that is still asserted"
        );
    }
}
